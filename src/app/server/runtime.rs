//! Session routes and responses never depend on the visible window.
use super::*;

impl ServerContext {
    pub(in crate::app) fn install_prepared_driver(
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

    pub(in crate::app) fn drain_pending_goal_operations(&mut self, session_id: Uuid) {
        let Some(operations) = self.pending_goal_operations.remove(&session_id) else {
            return;
        };
        if let Some(runtime) = self.runtimes.get(&session_id) {
            for operation in operations {
                runtime.driver.goal(operation);
            }
        }
    }

    pub(in crate::app) fn respond_permission(
        &mut self,
        session_id: Uuid,
        request_id: String,
        option_id: String,
    ) -> bool {
        let Some(runtime) = self.runtimes.get_mut(&session_id) else {
            return false;
        };
        if !runtime
            .pending_permission
            .as_ref()
            .is_some_and(|p| p.request_id == request_id)
        {
            return false;
        }
        runtime.driver.respond(request_id, option_id);
        runtime.controls_changed_at = Instant::now();
        runtime.pending_permission = None;
        // This is an optimistic display change. The daemon commits the
        // answer. Marking a local edit here would block its resync on error.
        if runtime.pending_user_input.is_none()
            && let Some(session) = self.state.sessions.iter_mut().find(|s| s.id == session_id)
        {
            session.status = SessionStatus::Working;
        }
        true
    }

    pub(in crate::app) fn finish_user_input(
        &mut self,
        session_id: Uuid,
        cancel: Option<&str>,
    ) -> bool {
        let Some(runtime) = self.runtimes.get_mut(&session_id) else {
            return false;
        };
        let Some(pending) = runtime
            .pending_user_input
            .take_if(|pending| cancel.is_none_or(|request_id| pending.request_id == request_id))
        else {
            return false;
        };
        let answers = if cancel.is_some() {
            Vec::new()
        } else {
            pending.answers()
        };
        runtime
            .driver
            .respond_user_input(pending.request_id, answers);
        runtime.controls_changed_at = Instant::now();
        if runtime.pending_permission.is_none()
            && let Some(session) = self.state.sessions.iter_mut().find(|s| s.id == session_id)
        {
            session.status = SessionStatus::Working;
        }
        true
    }
}
