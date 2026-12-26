use super::*;
use launcher_diagnostics::Event as Diagnostic;

/// Hydration carries the current row, but the newly attached driver has no
/// local stream phase yet. Only the active turn's tail can be continued.
pub(super) fn restored_stream_phase(session: &AgentSession) -> Option<StreamPhase> {
    let turn = session.active_turn_id()?;
    if let Some(block) = session.transcript_blocks.last()
        && block.turn_id == Some(turn)
        && block.after_message == session.messages.len()
    {
        let activity = block.activities.last()?;
        return Some(if activity.reasoning.is_some() && !activity.complete {
            StreamPhase::Reasoning
        } else {
            StreamPhase::Activity
        });
    }
    let last = session.messages.last()?;
    (last.turn_id == Some(turn) && last.role == MessageRole::Assistant && last.streaming)
        .then_some(StreamPhase::Text)
}

impl Launcher {
    pub(super) fn finish_streaming_assistant(&mut self, session_id: Uuid) {
        if let Some(session) = self.server.state.session_mut(session_id) {
            for message in &mut session.messages {
                if message.role == MessageRole::Assistant && message.streaming {
                    message.streaming = false;
                }
            }
        }
    }

    pub(super) fn append_text_delta(
        &mut self,
        session_id: Uuid,
        runtime: &mut SessionRuntime,
        delta: String,
    ) {
        let previous_phase = runtime.stream_phase;
        if previous_phase == Some(StreamPhase::Reasoning) {
            self.complete_reasoning_activity(session_id);
        }
        let continuing = previous_phase == Some(StreamPhase::Text);
        append_text_delta_to_session(
            &mut self.server.state.sessions,
            session_id,
            continuing,
            delta,
        );
        if !runtime.driver.authoritative_stream() {
            self.server.state.mark_session_dirty(session_id);
        }
        runtime.stream_phase = Some(StreamPhase::Text);
    }

    fn complete_reasoning_activity(&mut self, session_id: Uuid) {
        let Some(session) = self.server.state.session_mut(session_id) else {
            return;
        };
        let reasoning = session
            .transcript_blocks
            .iter_mut()
            .rev()
            .flat_map(|block| block.activities.iter_mut().rev())
            .find(|activity| activity.reasoning.is_some() && !activity.complete);
        if let Some(reasoning) = reasoning {
            reasoning.complete = true;
            session.updated_at = unix_time();
        }
    }

    pub(super) fn append_reasoning_delta(
        &mut self,
        session_id: Uuid,
        runtime: &mut SessionRuntime,
        delta: String,
    ) {
        let previous_phase = runtime.stream_phase;
        let continuing = previous_phase == Some(StreamPhase::Reasoning);
        if !continuing && delta.trim().is_empty() {
            return;
        }
        let now = unix_time_millis();
        if !continuing {
            self.finish_streaming_assistant(session_id);
        }
        if let Some(session) = self
            .server
            .state
            .session_for_projection(session_id, runtime.driver.authoritative_stream())
        {
            if continuing
                && let Some(reasoning) = session
                    .transcript_blocks
                    .last_mut()
                    .and_then(|block| block.activities.last_mut())
                    .and_then(|activity| activity.reasoning.as_mut())
            {
                reasoning.content.push_str(&delta);
                reasoning.finished_at_ms = now;
            } else {
                push_transcript_activity(
                    session,
                    ActivityItem::from_reasoning(
                        ReasoningBlock {
                            content: delta,
                            started_at_ms: now,
                            finished_at_ms: now,
                        },
                        false,
                    ),
                    matches!(
                        previous_phase,
                        Some(StreamPhase::Reasoning | StreamPhase::Activity)
                    ),
                );
            }
            session.updated_at = unix_time();
        }
        runtime.stream_phase = Some(StreamPhase::Reasoning);
    }

    pub(super) fn update_activity(
        &mut self,
        session_id: Uuid,
        runtime: &mut SessionRuntime,
        item: ActivityItem,
        cx: &mut Context<Self>,
    ) {
        let previous_phase = runtime.stream_phase;
        // A delayed result updates the original tool in place. It does not
        // introduce a new block between two chunks of the current reply.
        if let Some(session) = self.server.state.session_mut(session_id) {
            let turn_id = session.active_turn_id();
            for (block_index, block) in session.transcript_blocks.iter_mut().enumerate().rev() {
                if block.turn_id != turn_id {
                    break;
                }
                let matching = block.activities.iter_mut().rev().find(|activity| {
                    item.source_id
                        .as_ref()
                        .is_some_and(|id| activity.source_id.as_ref() == Some(id))
                        || (item.source_id.is_none()
                            && activity.title == item.title
                            && !activity.complete)
                });
                if let Some(activity) = matching {
                    let has_arguments = item.arguments.is_some();
                    let replaces_changes = !item.file_changes.is_empty();
                    let replaces_output = item.output_ref.is_some() || item.output.is_some();
                    let refresh_output = (replaces_output
                        && activity.output_ref != item.output_ref)
                        || (!activity.complete && item.complete && activity.output_ref.is_some());
                    let activity_id = activity.id;
                    activity.kind = item.kind;
                    activity.title = item.title;
                    if item.tool_name.is_some() {
                        activity.tool_name = item.tool_name;
                    }
                    if item.mcp_server.is_some() {
                        activity.mcp_server = item.mcp_server;
                    }
                    activity.complete = item.complete;
                    activity.failed = item.failed;
                    if item.detail.is_some() {
                        activity.detail = item.detail;
                    }
                    if item.arguments.is_some() {
                        activity.arguments = item.arguments;
                    }
                    if replaces_output {
                        activity.output = item.output;
                        activity.output_ref = item.output_ref;
                    }
                    if !item.image_urls.is_empty() {
                        activity.image_urls = item.image_urls;
                    }
                    if !item.file_changes.is_empty() {
                        activity.file_changes = item.file_changes;
                    }
                    if item.display_target.is_some()
                        && (activity.display_target.is_none() || has_arguments)
                    {
                        activity.display_target = item.display_target;
                    }
                    if item.display_description.is_some()
                        && (activity.display_description.is_none() || has_arguments)
                    {
                        activity.display_description = item.display_description;
                    }
                    if item.reasoning.is_some() {
                        activity.reasoning = item.reasoning;
                    }
                    session.updated_at = unix_time();
                    if replaces_changes && self.server.state.selected_session == Some(session_id) {
                        self.refresh_activity_diff(activity_id, block_index, cx);
                    }
                    if refresh_output && self.server.state.selected_session == Some(session_id) {
                        self.refresh_tool_output(activity_id, block_index, cx);
                    }
                    return;
                }
            }
        }
        if previous_phase == Some(StreamPhase::Text) {
            self.finish_streaming_assistant(session_id);
        }
        if previous_phase == Some(StreamPhase::Reasoning) {
            self.complete_reasoning_activity(session_id);
        }
        if let Some(session) = self.server.state.session_mut(session_id) {
            let continuing_work = matches!(
                previous_phase,
                Some(StreamPhase::Reasoning | StreamPhase::Activity)
            );
            push_transcript_activity(session, item, continuing_work);
            session.updated_at = unix_time();
        }
        runtime.stream_phase = Some(StreamPhase::Activity);
    }

    pub(super) fn complete_turn_blocks(&mut self, session_id: Uuid) {
        if let Some(session) = self.server.state.session_mut(session_id) {
            for block in &mut session.transcript_blocks {
                for activity in &mut block.activities {
                    activity.complete = true;
                }
            }
        }
    }

    pub(super) fn turn_has_assistant_message(&self, session_id: Uuid) -> bool {
        self.server
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .is_some_and(|session| {
                let Some(turn_id) = session.active_turn_id() else {
                    return false;
                };
                session.messages.iter().any(|message| {
                    message.role == MessageRole::Assistant && message.turn_id == Some(turn_id)
                })
            })
    }

    /// Whether the running turn was prompted — a provider-started wake has no
    /// user message of its own.
    pub(super) fn active_turn_has_user_message(&self, session_id: Uuid) -> bool {
        self.server
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .and_then(|session| {
                let turn_id = session.active_turn_id()?;
                Some(session.messages.iter().any(|message| {
                    message.turn_id == Some(turn_id) && message.role == MessageRole::User
                }))
            })
            .unwrap_or(false)
    }

    pub(super) fn accepts_turn_output(&mut self, session_id: Uuid) -> bool {
        // The turn begins at submission accept, before its prompt has reached
        // any provider. While preparation is still running, a reused runtime
        // could only be draining leftovers of a settled turn — output landing
        // in the new turn then would attribute stale text to it.
        if self
            .server
            .submission_preparations
            .contains_key(&session_id)
        {
            return false;
        }
        // The concrete event marks its own edit if a save is needed.
        self.server
            .state
            .sessions
            .iter_mut()
            .find(|s| s.id == session_id)
            .is_some_and(session_accepts_turn_output)
    }

    /// Returns whether the runtime should remain attached after this event.
    ///
    /// `allow_queue_drain` is false when the caller is flushing buffered
    /// events for a turn the user just stopped: a settling event must not
    /// start queued follow-ups then, because the user asked to stop, not to
    /// continue.
    pub(super) fn handle_driver_event(
        &mut self,
        session_id: Uuid,
        runtime: &mut SessionRuntime,
        event: DriverEvent,
        allow_queue_drain: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        runtime.last_active_at = Instant::now();
        let allow_queue_drain = allow_queue_drain && !runtime.driver.daemon_runtime();
        match event {
            DriverEvent::RuntimeEventCursorAdvanced(cursor) => {
                // Hydration can overtake buffered background output. Its
                // acknowledgement must never rewind the transcript cursor.
                if let Some(session) = self
                    .server
                    .state
                    .session_for_projection(session_id, runtime.driver.authoritative_stream())
                    && session.runtime_event_cursor.is_none_or(|old| {
                        old.epoch != cursor.epoch
                            || old.runtime_id != cursor.runtime_id
                            || old.sequence < cursor.sequence
                    })
                {
                    session.runtime_event_cursor = Some(cursor);
                }
            }
            DriverEvent::ProviderInstanceBound(instance) => {
                if let Some(session) = self.server.state.session_for_projection(session_id, true) {
                    session.provider_instance_id = Some(instance);
                }
            }
            DriverEvent::Connected { provider_cursor } => {
                runtime.last_driver_error = None;
                runtime.last_background_refresh_at = Instant::now();
                if !runtime.driver.daemon_runtime() {
                    runtime.driver.refresh_background_work();
                }
                if let Some(session) = self.server.state.session_mut(session_id) {
                    if let Some(ProviderResumeCursor::Claude {
                        resume_at: Some(message_id),
                        ..
                    }) = &provider_cursor
                    {
                        session.mark_active_turn_provider_resume_at(message_id.clone());
                    }
                    session.provider_cursor = provider_cursor;
                    if session.status == SessionStatus::Connecting {
                        session.status = SessionStatus::Working;
                    }
                }
            }
            DriverEvent::AgentPresetSelected(agent_preset) => {
                if let Some(session) = self.server.state.session_mut(session_id) {
                    session.agent_preset = agent_preset;
                }
            }
            DriverEvent::AutoTitleUpdated(title) => {
                if let Some(session) = self.server.state.session_mut(session_id) {
                    session.set_auto_title(title);
                }
            }
            DriverEvent::AvailableCommands(names) => {
                let first_report = self.server.available_commands_received.insert(session_id);
                if let Some(session) = self
                    .server
                    .state
                    .session_mut(session_id)
                    .filter(|session| first_report || session.available_commands != names)
                {
                    let provider = session.provider;
                    let project_id = session.project_id;
                    session.available_commands = names.clone();
                    self.record_provider_reported_commands(provider, Some(project_id), &names);
                    // The drain has no `Context`; the frame loop rebuilds the
                    // drawn index when it sees this. Only mark stale if the
                    // active session or composer provider could be affected.
                    if self.server.state.selected_session == Some(session_id)
                        || provider == self.active_composer_provider()
                    {
                        self.composer_sources_stale = true;
                    }
                }
            }
            DriverEvent::PromptSubmitted {
                message,
                turn_id,
                message_id,
                context,
            } => {
                // A prompt reached this runtime: another client's submission,
                // or the echo of this one. The session decides whether that
                // is news; a mirrored turn is marked for the next save so the
                // projection this client persists carries the prompt whose
                // reply it is about to stream.
                if let Some(session) = self.server.state.session_mut(session_id) {
                    if session.adopt_submitted_prompt(&message, turn_id, message_id) {
                        if let Some(context) = context
                            && let Some(user) =
                                session.messages.iter_mut().find(|m| m.id == message_id)
                        {
                            user.display_content = context.display_content;
                            user.attachments = context.attachments;
                        }
                        session.queued_messages.retain(|m| m.id != message_id);
                    }
                    let mut event = Diagnostic::scoped(
                        "desktop.prompt_received",
                        session_id,
                        runtime.runtime_id,
                    );
                    event.turn = Some(turn_id);
                    event.provider = Some(session.provider.id());
                    if session.active_turn_id() == Some(turn_id) {
                        runtime.awaiting_text = Some((turn_id, Instant::now()));
                        event.emit();
                    } else {
                        event.cause = Some("turn_mismatch");
                        event.warn();
                    }
                }
            }
            DriverEvent::TurnStarted => {
                runtime.last_driver_error = None;
                if let Some(session) = self.server.state.session_mut(session_id) {
                    if session.active_turn_id().is_some() {
                        // Covers submissions and the optimistic pursuit turn
                        // a `/goal` began: the provider's start confirms it.
                        session.mark_active_turn_provider_started();
                        if session.status != SessionStatus::Waiting {
                            session.status = SessionStatus::Working;
                        }
                    } else if matches!(
                        session.provider,
                        ProviderKind::Codex | ProviderKind::Claude | ProviderKind::OpenCode
                    ) {
                        // Some providers start turns on their own: Codex goal
                        // continuation pursues an active goal whenever the
                        // thread is idle, Claude Code re-enters the model
                        // once a backgrounded command, subagent or monitor
                        // settles, and OpenCode's shared service resumes a
                        // session after a restart or runs one the user's own
                        // client prompted. Give the turn a transcript home —
                        // there is no user message for it — so its work
                        // streams in instead of being dropped.
                        runtime.awaiting_text = None;
                        session.begin_provider_turn();
                        session.mark_active_turn_provider_started();
                        session.status = SessionStatus::Working;
                        self.server.state.mark_session_dirty(session_id);
                    }
                }
            }
            DriverEvent::TurnParked => {
                // The reply ended while detached work the provider will wake
                // the session for is still running. The turn stays open for
                // that wake; only its streaming state settles, and the session
                // shows the wait instead of a finish. A prompted turn announces
                // the wait once; a wake that parks again stays quiet.
                if self
                    .server
                    .state
                    .sessions
                    .iter()
                    .find(|session| session.id == session_id)
                    .and_then(AgentSession::active_turn_id)
                    .is_none()
                {
                    return true;
                }
                self.settle_foreground_work(session_id, BackgroundWorkStatus::Completed);
                let previous_kinds = self.snapshot_selected_transcript_rows(session_id);
                let announce = !self.window_active(cx)
                    && !runtime.park_announced
                    && self.active_turn_has_user_message(session_id);
                let task_notification = announce
                    .then(|| {
                        self.server
                            .state
                            .sessions
                            .iter()
                            .find(|session| session.id == session_id)
                            .map(|session| {
                                if session.display_title() == AgentSession::DEFAULT_TITLE {
                                    tr!("session.new_task")
                                } else {
                                    session.display_title().to_owned()
                                }
                            })
                    })
                    .flatten();
                self.finish_streaming_assistant(session_id);
                self.complete_turn_blocks(session_id);
                runtime.stream_phase = None;
                runtime.park_announced = true;
                if let Some(session) = self.server.state.session_mut(session_id) {
                    session.status = SessionStatus::Background;
                    session.updated_at = unix_time();
                }
                if let Some(previous_kinds) = previous_kinds.as_deref() {
                    self.splice_active_transcript_rows_after_visibility_change(previous_kinds);
                }
                if let Some(title) = task_notification {
                    crate::platform::show_task_notification(
                        &registry::SessionKey {
                            server: self.server.key(),
                            session_id,
                        }
                        .notification_tag(),
                        &title,
                        &tr!("session.turn_waiting_background"),
                        cx,
                    );
                }
            }
            DriverEvent::TextDelta(delta) => {
                let accepted = self.accepts_turn_output(session_id);
                let nonempty = !delta.is_empty();
                if accepted {
                    self.append_text_delta(session_id, runtime, delta);
                }
                if nonempty && let Some((turn, started)) = runtime.awaiting_text.take() {
                    let mut event =
                        Diagnostic::scoped("desktop.first_text", session_id, runtime.runtime_id);
                    event.turn = Some(turn);
                    event.elapsed_ms = Some(started.elapsed().as_millis() as u64);
                    if accepted {
                        event.emit();
                    } else {
                        event.cause = Some("output_ignored");
                        event.warn();
                    }
                }
            }
            DriverEvent::ReasoningDelta(delta) => {
                if self.accepts_turn_output(session_id) {
                    self.append_reasoning_delta(session_id, runtime, delta);
                }
            }
            DriverEvent::Activity {
                id,
                kind,
                title,
                detail,
                complete,
            } => {
                if self.accepts_turn_output(session_id) {
                    let refresh_branch = should_refresh_branch_after_activity(kind, complete)
                        && self.server.state.selected_session == Some(session_id);
                    let item = ActivityItem::new(id, kind, title, detail, complete);
                    self.observe_foreground_command_activity(session_id, &item);
                    self.update_activity(session_id, runtime, item, cx);
                    if refresh_branch {
                        self.refresh_after_workspace_activity(cx);
                    }
                }
            }
            DriverEvent::RichActivity(item) => {
                if self.accepts_turn_output(session_id) {
                    let refresh_branch =
                        should_refresh_branch_after_activity(item.kind, item.complete)
                            && self.server.state.selected_session == Some(session_id);
                    self.observe_foreground_command_activity(session_id, &item);
                    self.update_activity(session_id, runtime, item, cx);
                    if refresh_branch {
                        self.refresh_after_workspace_activity(cx);
                    }
                }
            }
            DriverEvent::RestoreSubagents(items) => {
                self.restore_subagents(session_id, items);
            }
            DriverEvent::BackgroundWork(event) => {
                // Background work belongs to the session and can outlive
                // the current turn, so it bypasses `accepts_turn_output`.
                self.handle_background_work_event(session_id, event);
            }
            DriverEvent::Permission {
                request_id,
                title,
                detail,
                options,
            } => {
                if self.accepts_turn_output(session_id) {
                    runtime.pending_permission = Some(PendingPermission {
                        request_id,
                        title,
                        detail,
                        options,
                    });
                    if let Some(session) = self.server.state.session_mut(session_id) {
                        session.status = SessionStatus::Waiting;
                    }
                }
            }
            DriverEvent::UserInputRequested {
                request_id,
                questions,
            } => {
                if self.accepts_turn_output(session_id) && !questions.is_empty() {
                    runtime.pending_user_input = Some(PendingUserInput::new(request_id, questions));
                    if self.server.state.selected_session == Some(session_id) {
                        self.user_input_answer
                            .update(cx, |input, cx| input.clear(cx));
                    }
                    if let Some(session) = self.server.state.session_mut(session_id) {
                        session.status = SessionStatus::Waiting;
                    }
                }
            }
            DriverEvent::ComputerUseUpdated(state) => {
                if self.accepts_turn_output(session_id) {
                    Self::upsert_computer_use_preview(session_id, runtime, state, cx);
                }
            }
            DriverEvent::AccessModeAdjusted {
                requested,
                effective,
            } => {
                if self.server.state.selected_session == Some(session_id) {
                    self.show_warning_toast(tr!(
                        "mode.adjusted",
                        requested = requested.label(),
                        effective = effective.label()
                    ));
                }
                runtime.effective_access = Some((requested, effective));
            }
            DriverEvent::RequestResolved { request_id } => {
                if runtime
                    .pending_permission
                    .as_ref()
                    .is_some_and(|p| p.request_id == request_id)
                {
                    runtime.pending_permission = None;
                }
                if runtime
                    .pending_user_input
                    .as_ref()
                    .is_some_and(|p| p.request_id == request_id)
                {
                    runtime.pending_user_input = None;
                }
                runtime.controls_changed_at = Instant::now();
                if runtime.pending_permission.is_none()
                    && runtime.pending_user_input.is_none()
                    && let Some(session) = self.server.state.session_mut(session_id)
                    && session.status == SessionStatus::Waiting
                {
                    session.status = SessionStatus::Working;
                }
            }
            DriverEvent::SteerReceipt(receipt) => {
                use launcher_protocol::model::SteerOutcome;
                if receipt.outcome == SteerOutcome::Pending {
                    if let Some(session) = self.server.state.session_mut(session_id) {
                        session.apply_steer_receipt(&receipt);
                    }
                    return true;
                }
                if matches!(
                    receipt.outcome,
                    SteerOutcome::Accepted | SteerOutcome::Unconfirmed
                ) && self.server.state.sessions.iter().any(|s| {
                    s.id == session_id
                        && s.active_turn_id() == Some(receipt.turn_id)
                        && !s.messages.iter().any(|m| m.id == receipt.submission.id)
                }) {
                    self.finish_streaming_assistant(session_id);
                    self.complete_reasoning_activity(session_id);
                    runtime.stream_phase = None;
                }
                let mine = runtime
                    .pending_steers
                    .iter()
                    .position(|s| s.queued_message_id == Some(receipt.submission.id))
                    .and_then(|i| runtime.pending_steers.remove(i));
                if let Some(session) = self.server.state.session_mut(session_id) {
                    session.apply_steer_receipt(&receipt);
                    if allow_queue_drain
                        && receipt.outcome == SteerOutcome::Queued
                        && session.status == SessionStatus::Idle
                        && session.turns.last().is_some_and(|t| {
                            t.id == receipt.turn_id && t.status == TurnStatus::Completed
                        })
                    {
                        self.server.pending_queue_drains.push(session_id);
                    }
                }
                if mine.is_some()
                    && self.server.state.selected_session == Some(session_id)
                    && let Some(reason) = &receipt.reason
                {
                    if receipt.outcome == SteerOutcome::Unconfirmed {
                        self.show_warning_toast(reason.clone());
                    } else {
                        self.show_toast(tr!(
                            "session.steer_rejected",
                            error = compact_driver_error(reason)
                        ));
                    }
                }
            }
            DriverEvent::SteerUnconfirmed { message, reason } => {
                if let Some(submission) = take_legacy_steer(
                    runtime.driver.authoritative_stream(),
                    &mut runtime.pending_steers,
                    &message,
                ) {
                    self.restore_paused_submission(session_id, submission, cx);
                    self.show_warning_toast(reason);
                }
            }
            DriverEvent::SteerAccepted { message } => {
                let submission = take_legacy_steer(
                    runtime.driver.authoritative_stream(),
                    &mut runtime.pending_steers,
                    &message,
                )
                .unwrap_or_else(|| ComposerSubmission::plain(message));
                self.finish_streaming_assistant(session_id);
                self.complete_reasoning_activity(session_id);
                runtime.stream_phase = None;
                // The provider folded the message into the live turn. Append
                // it to the same turn so the transcript mirrors the provider
                // conversation (no new turn boundary).
                if let Some(session) = self.server.state.session_mut(session_id) {
                    accept_legacy_steer(session, submission);
                }
            }
            DriverEvent::SteerRejected { message, reason } => {
                let Some(submission) = take_legacy_steer(
                    runtime.driver.authoritative_stream(),
                    &mut runtime.pending_steers,
                    &message,
                ) else {
                    return true;
                };
                let (busy, settled_cleanly) = self
                    .server
                    .state
                    .sessions
                    .iter()
                    .find(|session| session.id == session_id)
                    .map(|session| {
                        let settled_cleanly = session
                            .turns
                            .last()
                            .is_some_and(|turn| turn.status == TurnStatus::Completed);
                        (session.is_busy(), settled_cleanly)
                    })
                    .unwrap_or((false, false));
                if busy {
                    self.enqueue_follow_up_submission(session_id, submission, cx);
                    if self.server.state.selected_session == Some(session_id) {
                        self.show_toast(tr!(
                            "session.steer_rejected",
                            error = compact_driver_error(&reason)
                        ));
                    }
                } else if settled_cleanly {
                    // The turn settled before the steer arrived; run the
                    // message as a fresh turn instead of losing it. Submission
                    // is deferred through the queue-drain pass because this
                    // session's runtime is detached from the map while its
                    // events are handled — an inline submit would spawn a
                    // second driver process only to have it clobbered when the
                    // drain re-inserts the detached runtime.
                    if let Some(session) = self.server.state.session_mut(session_id) {
                        session
                            .queued_messages
                            .insert(0, submission.into_queued_message());
                    }
                    if allow_queue_drain {
                        self.server.pending_queue_drains.push(session_id);
                    }
                } else {
                    // The user stopped the turn (or the provider died) before
                    // the steer landed. Keep the message visible and
                    // user-controlled instead of auto-running it.
                    self.enqueue_follow_up_submission(session_id, submission, cx);
                }
            }
            DriverEvent::PlanUsageUpdated(usage) => {
                if let Some(provider) = self
                    .server
                    .state
                    .sessions
                    .iter()
                    .find(|session| session.id == session_id)
                    .map(|session| session.provider)
                    && self.provider_enabled(provider)
                {
                    self.server.plan_usage.insert(provider, usage);
                    self.server
                        .plan_usage_received_at
                        .insert(provider, unix_time() as i64);
                    self.server.plan_usage_error.remove(&provider);
                    self.server.plan_usage_unconfigured.remove(&provider);
                    self.server
                        .plan_usage_checked_at
                        .insert(provider, std::time::SystemTime::now());
                }
            }
            DriverEvent::GoalUpdated(goal) => {
                // Conversation meta like usage: it applies regardless of turn
                // state, and `None` means the provider cleared the goal.
                if goal.is_some() {
                    self.server
                        .goal_observed_at
                        .insert(session_id, Instant::now());
                } else {
                    self.server.goal_observed_at.remove(&session_id);
                }
                if let Some(session) = self.server.state.session_mut(session_id) {
                    if let Some(goal) = &goal
                        && session.messages.is_empty()
                    {
                        // A goal-first task is named after its objective
                        // until the provider reports a better title.
                        session.set_title_from_prompt(&goal.objective);
                    }
                    if session.thread_goal != goal {
                        session.thread_goal = goal;
                        self.server.state.mark_session_dirty(session_id);
                    }
                }
            }
            DriverEvent::UsageUpdated {
                context_tokens,
                context_window,
            } => {
                // Conversation usage still applies while a cancelled turn drains.
                if let Some(session) = self.server.state.session_mut(session_id) {
                    let usage = session.context_usage.get_or_insert(ContextUsage::default());
                    if let Some(tokens) = context_tokens {
                        usage.tokens = tokens;
                    }
                    if let Some(window) = context_window {
                        usage.window = Some(window);
                    }
                    self.server.state.mark_session_dirty(session_id);
                }
            }
            DriverEvent::TurnInterrupted => {
                let previous_kinds = self.snapshot_selected_transcript_rows(session_id);
                self.finish_streaming_assistant(session_id);
                self.complete_turn_blocks(session_id);
                self.settle_foreground_work(session_id, BackgroundWorkStatus::Stopped);
                if let Some(session) = self.server.state.session_mut(session_id) {
                    session.status = SessionStatus::Idle;
                }
                self.finish_active_turn(session_id, TurnStatus::Interrupted);
                runtime.awaiting_text = None;
                runtime.stream_phase = None;
                runtime.park_announced = false;
                runtime.pending_permission = None;
                runtime.pending_user_input = None;
                runtime.computer_use_previews.clear();
                if self.server.state.selected_session == Some(session_id) {
                    self.workspace_queries_stale = true;
                }
                if let Some(previous_kinds) = previous_kinds.as_deref() {
                    self.splice_active_transcript_rows_after_visibility_change(previous_kinds);
                }
            }
            DriverEvent::TurnFinished { success, summary } => {
                runtime.awaiting_text = None;
                self.settle_foreground_work(
                    session_id,
                    if success {
                        BackgroundWorkStatus::Completed
                    } else {
                        BackgroundWorkStatus::Failed
                    },
                );
                let previous_kinds = self.snapshot_selected_transcript_rows(session_id);
                runtime.last_driver_error = None;
                // A settled turn moved the account's rate-limit needles; ask
                // that provider's plan meter to refresh once its backoff
                // allows.
                if let Some(provider) = self
                    .server
                    .state
                    .sessions
                    .iter()
                    .find(|session| session.id == session_id)
                    .map(|session| session.provider)
                    && self.provider_enabled(provider)
                {
                    self.server.plan_usage_stale.insert(provider);
                }
                if self
                    .server
                    .state
                    .sessions
                    .iter()
                    .find(|session| session.id == session_id)
                    .and_then(AgentSession::active_turn_id)
                    .is_none()
                {
                    return true;
                }
                let task_notification = (!self.window_active(cx)).then(|| {
                    self.server
                        .state
                        .sessions
                        .iter()
                        .find(|session| session.id == session_id)
                        .map(|session| {
                            let title = if session.display_title() == AgentSession::DEFAULT_TITLE {
                                tr!("session.new_task")
                            } else {
                                session.display_title().to_owned()
                            };
                            let body = if success {
                                tr!("session.turn_completed")
                            } else {
                                tr!("session.stopped")
                            };
                            (title, body)
                        })
                });
                self.finish_streaming_assistant(session_id);
                self.complete_turn_blocks(session_id);
                runtime.stream_phase = None;
                runtime.park_announced = false;
                let needs_fallback = !self.turn_has_assistant_message(session_id);
                if let Some(session) = self.server.state.session_mut(session_id) {
                    session.status = if success {
                        SessionStatus::Idle
                    } else {
                        SessionStatus::Failed
                    };
                    if needs_fallback {
                        session.push_message(
                            MessageRole::Assistant,
                            summary.unwrap_or_else(|| {
                                if success {
                                    tr!("session.turn_completed")
                                } else {
                                    tr!("session.stopped_before_response")
                                }
                            }),
                        );
                    }
                }
                if !runtime.driver.daemon_runtime() {
                    if success {
                        self.mark_session_unread_if_unseen(session_id, cx);
                    } else {
                        self.clear_session_unread(session_id);
                    }
                }
                if let Some((turn, _)) = self.finish_active_turn(
                    session_id,
                    if success {
                        TurnStatus::Completed
                    } else {
                        TurnStatus::Failed
                    },
                ) {
                    let mut event =
                        Diagnostic::scoped("desktop.turn_settled", session_id, runtime.runtime_id);
                    event.turn = Some(turn);
                    if success {
                        event.source = Some("completed");
                        event.emit();
                    } else {
                        event.source = Some("failed");
                        event.error();
                    }
                }
                runtime.pending_permission = None;
                runtime.pending_user_input = None;
                if !runtime.driver.daemon_runtime() {
                    runtime.driver.cancel_computer_use();
                }
                // The agent may have edited files or switched branches, so the
                // cached view of the workspace is no longer trustworthy. This
                // handler has no `Context`, so the drain loop acts on the flag.
                if self.server.state.selected_session == Some(session_id) {
                    self.workspace_queries_stale = true;
                }
                runtime.computer_use_previews.clear();
                if !runtime.driver.daemon_runtime() {
                    runtime.driver.refresh_background_work();
                }
                if allow_queue_drain && success {
                    // Start the next queued follow-up once the runtime has
                    // been re-inserted so the same process is reused.
                    self.server.pending_queue_drains.push(session_id);
                }
                if let Some(previous_kinds) = previous_kinds.as_deref() {
                    self.splice_active_transcript_rows_after_visibility_change(previous_kinds);
                }
                if let Some(Some((title, body))) = task_notification {
                    crate::platform::show_task_notification(
                        &registry::SessionKey {
                            server: self.server.key(),
                            session_id,
                        }
                        .notification_tag(),
                        &title,
                        &body,
                        cx,
                    );
                }
            }
            DriverEvent::Error(error) => {
                let mut event =
                    Diagnostic::scoped("desktop.driver_error", session_id, runtime.runtime_id);
                event.turn = self
                    .server
                    .state
                    .sessions
                    .iter()
                    .find(|s| s.id == session_id)
                    .and_then(AgentSession::active_turn_id);
                event.classify_only(&error);
                event.error();
                let error = compact_driver_error(&error);
                runtime.last_driver_error = Some(error.clone());
                if self.server.state.selected_session == Some(session_id) {
                    self.show_toast(error.clone());
                }
                // An optimistic pursuit turn has no submission to fail with.
                // Unwind it so the error cannot strand a spinner; if the
                // pursuit does start later, its own start report recreates
                // the turn.
                self.unwind_unconfirmed_pursuit_turn(session_id);
                let has_active_turn = self
                    .server
                    .state
                    .sessions
                    .iter()
                    .find(|session| session.id == session_id)
                    .and_then(AgentSession::active_turn_id)
                    .is_some();
                let should_append = has_active_turn
                    && !self.turn_has_assistant_message(session_id)
                    && self
                        .server
                        .state
                        .sessions
                        .iter()
                        .find(|session| session.id == session_id)
                        .is_some_and(|session| session.status != SessionStatus::Working);
                if let Some(session) = self.server.state.session_mut(session_id)
                    && has_active_turn
                {
                    if session.status != SessionStatus::Working {
                        session.status = SessionStatus::Failed;
                    }
                    if should_append {
                        session.push_message(MessageRole::Assistant, error);
                    }
                }
            }
            DriverEvent::ProcessExited => {
                self.mark_background_work_lost(session_id);
                let previous_kinds = self.snapshot_selected_transcript_rows(session_id);
                self.finish_streaming_assistant(session_id);
                self.complete_turn_blocks(session_id);
                runtime.stream_phase = None;
                runtime.pending_permission = None;
                runtime.pending_user_input = None;
                if !runtime.driver.daemon_runtime() {
                    runtime.driver.cancel_computer_use();
                }
                runtime.computer_use_previews.clear();
                let needs_fallback = !self.turn_has_assistant_message(session_id);
                let failure_message = runtime
                    .last_driver_error
                    .take()
                    .unwrap_or_else(|| tr!("session.codex_exited_before_response"));
                let should_finish_turn = if let Some(session) =
                    self.server.state.session_mut(session_id)
                    && session.status.is_busy()
                {
                    session.status = SessionStatus::Failed;
                    session.updated_at = unix_time();
                    if needs_fallback {
                        session.push_message(MessageRole::Assistant, failure_message);
                    }
                    true
                } else {
                    false
                };
                self.clear_session_unread(session_id);
                if should_finish_turn
                    && let Some((turn, _)) = self.finish_active_turn(session_id, TurnStatus::Failed)
                {
                    let mut event = Diagnostic::scoped(
                        "desktop.runtime_interrupted",
                        session_id,
                        runtime.runtime_id,
                    );
                    event.turn = Some(turn);
                    event.error();
                    if self.server.state.selected_session == Some(session_id) {
                        self.workspace_queries_stale = true;
                    }
                }
                if let Some(previous_kinds) = previous_kinds.as_deref() {
                    self.splice_active_transcript_rows_after_visibility_change(previous_kinds);
                }
                return false;
            }
        }
        true
    }

    fn upsert_computer_use_preview(
        session_id: Uuid,
        runtime: &mut SessionRuntime,
        state: ComputerUseState,
        cx: &mut Context<Self>,
    ) {
        if !state.visible {
            return;
        }
        let Some(window_id) = state.target.as_ref().map(|target| target.window_id) else {
            return;
        };
        let mut preview = if let Some(index) =
            runtime.computer_use_previews.iter().position(|preview| {
                preview
                    .target
                    .as_ref()
                    .is_some_and(|target| target.window_id == window_id)
            }) {
            if !runtime.computer_use_previews[index].visible {
                return;
            }
            runtime.computer_use_previews.remove(index)
        } else {
            ComputerUsePreview {
                target: None,
                phase: state.phase,
                visible: state.visible,
                frames: Default::default(),
                decode_task: None,
            }
        };
        preview.target = state.target;
        preview.phase = state.phase;
        preview.visible = state.visible;
        if let Some(image_url) = state.image_url {
            let generation = preview.frames.begin();
            // Dropping the prior task also prevents a dismissed/recreated
            // window or replaced runtime from receiving its stale completion.
            preview.decode_task = None;
            let renderer = cx.svg_renderer();
            let current_source = preview.frames.current.as_ref().map(|frame| frame.source_id);
            let decode = cx.background_executor().spawn(async move {
                crate::computer_use::decode_preview_image_url(&image_url, renderer, current_source)
                    .ok()
                    .flatten()
            });
            preview.decode_task = Some(cx.spawn(async move |this, cx| {
                let image = decode.await;
                let _ = this.update(cx, |this, cx| {
                    let Some(preview) =
                        this.server
                            .runtimes
                            .get_mut(&session_id)
                            .and_then(|runtime| {
                                runtime.computer_use_previews.iter_mut().find(|preview| {
                                    preview
                                        .target
                                        .as_ref()
                                        .is_some_and(|target| target.window_id == window_id)
                                })
                            })
                    else {
                        return;
                    };
                    let image = image.map(|(source_id, image)| {
                        crate::computer_use::PreviewImage::new(source_id, image, cx)
                    });
                    if preview.frames.complete(generation, image) {
                        cx.notify();
                    }
                });
            }));
        }
        runtime.computer_use_previews.push(preview);
    }
}

/// Foreground output is stronger evidence of a started provider turn than a
/// replayed lifecycle cursor. Repair both pieces of transient state here so a
/// runtime attachment that missed `TurnStarted` cannot leave Cmd-Enter
/// permanently falling back to the follow-up queue while output is visible.
pub(super) fn session_accepts_turn_output(session: &mut AgentSession) -> bool {
    if session.active_turn_id().is_none() || !session.status.is_busy() {
        return false;
    }
    session.mark_active_turn_provider_started();
    if session.status == SessionStatus::Connecting {
        session.status = SessionStatus::Working;
    }
    true
}

/// A completed edit or shell command is the earliest provider-neutral point at
/// which its filesystem effects are stable enough to re-read. The actual Git
/// work remains behind the branch cache's background fetch.
pub(super) fn should_refresh_branch_after_activity(
    kind: crate::model::ActivityKind,
    complete: bool,
) -> bool {
    complete
        && matches!(
            kind,
            crate::model::ActivityKind::Command | crate::model::ActivityKind::FileChange
        )
}

pub(super) fn push_transcript_activity(
    session: &mut AgentSession,
    item: ActivityItem,
    continuing_work: bool,
) {
    let after_message = session.messages.len();
    let turn_id = session.active_turn_id();
    if continuing_work
        && let Some(block) = session.transcript_blocks.last_mut()
        && block.after_message == after_message
        && block.turn_id == turn_id
    {
        block.activities.push(item);
    } else {
        session.transcript_blocks.push(TranscriptBlock {
            after_message,
            turn_id,
            activities: vec![item],
        });
    }
}

pub(super) fn stream_delta_kind(event: &DriverEvent) -> Option<StreamDeltaKind> {
    match event {
        DriverEvent::TextDelta(_) => Some(StreamDeltaKind::Text),
        DriverEvent::ReasoningDelta(_) => Some(StreamDeltaKind::Reasoning),
        _ => None,
    }
}

pub(super) fn stream_delta_text(event: &DriverEvent, kind: StreamDeltaKind) -> Option<&str> {
    match (kind, event) {
        (StreamDeltaKind::Text, DriverEvent::TextDelta(text))
        | (StreamDeltaKind::Reasoning, DriverEvent::ReasoningDelta(text)) => Some(text),
        _ => None,
    }
}

pub(super) fn compact_driver_error(error: &str) -> String {
    const MAX_LINES: usize = 6;
    const MAX_CHARS: usize = 800;

    let lines = error.lines().collect::<Vec<_>>();
    let mut compact = lines
        .iter()
        .take(MAX_LINES)
        .copied()
        .collect::<Vec<_>>()
        .join("\n");
    if lines.len() > MAX_LINES {
        compact.push_str("\n…");
    }
    if compact.chars().count() > MAX_CHARS {
        compact = compact.chars().take(MAX_CHARS - 1).collect();
        compact.push('…');
    }
    compact
}

/// Coalesce every adjacent delta of one kind while retaining provider order.
/// Runtime cursors are acknowledgements rather than visible boundaries, so the
/// newest cursor follows the combined delta. The full text enters layout in
/// this pass; Markdown's paint-only veil provides the progressive dissolve.
pub(super) fn pop_stream_batch(
    events: &mut VecDeque<DriverEvent>,
    kind: StreamDeltaKind,
) -> Option<DriverEvent> {
    let mut chunk = String::new();
    let mut latest_cursor = None;
    loop {
        match events.front() {
            Some(DriverEvent::RuntimeEventCursorAdvanced(_)) => {
                latest_cursor = events.pop_front();
            }
            Some(event) if stream_delta_text(event, kind).is_some() => {
                let event = events.pop_front()?;
                match (kind, event) {
                    (StreamDeltaKind::Text, DriverEvent::TextDelta(text))
                    | (StreamDeltaKind::Reasoning, DriverEvent::ReasoningDelta(text)) => {
                        if chunk.is_empty() {
                            chunk = text;
                        } else {
                            chunk.push_str(&text);
                        }
                    }
                    _ => unreachable!("the stream kind was checked before removing the event"),
                }
            }
            _ => break,
        }
    }
    if let Some(cursor) = latest_cursor {
        events.push_front(cursor);
    }
    match kind {
        StreamDeltaKind::Text => Some(DriverEvent::TextDelta(chunk)),
        StreamDeltaKind::Reasoning => Some(DriverEvent::ReasoningDelta(chunk)),
    }
}

pub(super) fn append_text_delta_to_session(
    sessions: &mut [AgentSession],
    session_id: Uuid,
    continuing: bool,
    delta: String,
) {
    let Some(session) = sessions.iter_mut().find(|session| session.id == session_id) else {
        return;
    };
    if !continuing {
        for message in &mut session.messages {
            if message.role == MessageRole::Assistant && message.streaming {
                message.streaming = false;
            }
        }
    }
    let existing = continuing.then(|| {
        session
            .messages
            .iter_mut()
            .rev()
            .find(|message| message.role == MessageRole::Assistant && message.streaming)
    });
    if let Some(Some(message)) = existing {
        message.content.push_str(&delta);
    } else {
        let mut message = match session.active_turn_id() {
            Some(turn_id) => Message::new_for_turn(MessageRole::Assistant, delta, turn_id),
            None => Message::new(MessageRole::Assistant, delta),
        };
        message.streaming = true;
        session.messages.push(message);
    }
    session.updated_at = unix_time();
}

// A raw echo may belong to another client. Only an ID-bearing receipt can
// complete a submission on the authoritative transport.
fn take_legacy_steer(
    authoritative: bool,
    pending: &mut VecDeque<ComposerSubmission>,
    message: &str,
) -> Option<ComposerSubmission> {
    if authoritative {
        return None;
    }
    let index = pending.iter().position(|s| s.prompt == message)?;
    pending.remove(index)
}

fn accept_legacy_steer(session: &mut AgentSession, submission: ComposerSubmission) {
    let mut user = Message::new(MessageRole::User, submission.prompt)
        .with_presentation(submission.display_content, submission.attachments);
    user.turn_id = session.active_turn_id();
    // Only a locally matched submission identifies a queue row. A raw echo
    // from another client can have exactly the same transport text.
    if let Some(id) = submission.queued_message_id {
        session.queued_messages.retain(|q| q.id != id);
        if session.messages.iter().any(|m| m.id == id) {
            return;
        }
        user.id = id;
    }
    session.updated_at = user.created_at;
    session.messages.push(user);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_acceptance_consumes_only_the_matched_queue_identity() {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        let turn = session.begin_turn("question");
        let first = QueuedMessage::with_presentation("expanded", Some("/typed".into()), vec![]);
        let second = QueuedMessage::new("expanded");
        session.queued_messages = vec![first.clone(), second.clone()];
        let mut pending = VecDeque::from([ComposerSubmission::from_queued_message(first.clone())]);
        let submission = take_legacy_steer(false, &mut pending, "expanded").unwrap();
        accept_legacy_steer(&mut session, submission.clone());
        accept_legacy_steer(&mut session, submission);
        assert_eq!(session.messages.len(), 2);
        let user = &session.messages[1];
        assert_eq!(user.id, first.id);
        assert_eq!(user.turn_id, Some(turn));
        assert_eq!(user.visible_content(), "/typed");
        assert_eq!(user.content, "expanded");
        assert_eq!(session.queued_messages.len(), 1);
        assert_eq!(session.queued_messages[0].id, second.id);
    }

    #[test]
    fn raw_steer_echo_never_consumes_an_unrelated_or_authoritative_submission() {
        let mut pending = VecDeque::from([ComposerSubmission::plain("mine".into())]);
        assert!(take_legacy_steer(true, &mut pending, "mine").is_none());
        assert!(take_legacy_steer(false, &mut pending, "theirs").is_none());
        assert_eq!(
            take_legacy_steer(false, &mut pending, "mine")
                .unwrap()
                .prompt,
            "mine"
        );
        assert!(pending.is_empty());
    }

    #[test]
    fn attach_continues_only_an_open_row_in_the_active_turn() {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        session.begin_turn("Question");
        assert_eq!(restored_stream_phase(&session), None);
        let id = session.id;
        append_text_delta_to_session(std::slice::from_mut(&mut session), id, false, "One".into());
        let continuing = restored_stream_phase(&session) == Some(StreamPhase::Text);
        append_text_delta_to_session(
            std::slice::from_mut(&mut session),
            id,
            continuing,
            " two".into(),
        );
        assert_eq!(session.messages.last().unwrap().content, "One two");
        session.messages.last_mut().unwrap().streaming = false;
        push_transcript_activity(
            &mut session,
            ActivityItem::from_reasoning(
                ReasoningBlock {
                    content: "Thinking".into(),
                    started_at_ms: 1,
                    finished_at_ms: 2,
                },
                false,
            ),
            false,
        );
        assert_eq!(
            restored_stream_phase(&session),
            Some(StreamPhase::Reasoning)
        );
        session.transcript_blocks[0].activities[0].complete = true;
        assert_eq!(restored_stream_phase(&session), Some(StreamPhase::Activity));
        session.finish_active_turn(TurnStatus::Completed);
        assert_eq!(restored_stream_phase(&session), None);
    }
}
