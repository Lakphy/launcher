//! Inputs outside the normal composer draft and task save queues.
//! Only the managed desktop keeps a private, manual recovery copy.
use super::*;

#[derive(serde::Serialize)]
struct UnsavedFile {
    session_id: Option<Uuid>,
    workspace: Option<PathBuf>,
    relative_path: String,
    text: String,
}

#[derive(Default, serde::Serialize)]
struct UnsavedInputs {
    preparing: HashMap<Uuid, ComposerSubmission>,
    submitted: HashMap<Uuid, Message>,
    steering: HashMap<Uuid, VecDeque<ComposerSubmission>>,
    editing: Option<(Uuid, Uuid, String)>,
    files: Vec<UnsavedFile>,
}

impl UnsavedInputs {
    fn is_empty(&self) -> bool {
        self.preparing.is_empty()
            && self.submitted.is_empty()
            && self.steering.is_empty()
            && self.editing.is_none()
            && self.files.is_empty()
    }

    // The driver can have accepted a command into its local channel while
    // neither the provider nor the task writer has confirmed the prompt.
    fn capture_submissions(&mut self, sessions: &[AgentSession]) {
        for session in sessions {
            if !self.preparing.contains_key(&session.id)
                && let Some(turn) = session.turns.last()
                && turn.status == TurnStatus::Running
                && !turn.provider_turn_started
                && let Some(message) = session
                    .messages
                    .iter()
                    .rev()
                    .find(|m| m.turn_id == Some(turn.id) && m.role == MessageRole::User)
            {
                self.submitted.insert(session.id, message.clone());
            }
        }
    }

    fn capture_editors(
        &mut self,
        session_id: Option<Uuid>,
        editors: &HashMap<String, RightPanelFileEditor>,
        cx: &App,
    ) {
        for (path, editor) in editors {
            if editor.dirty && !editor.reading {
                self.files.push(UnsavedFile {
                    session_id,
                    workspace: editor.workspace.clone(),
                    relative_path: path.clone(),
                    text: editor.state.read(cx).content().to_owned(),
                });
            }
        }
    }
}

impl Launcher {
    pub(super) fn recover_unsaved_inputs_on_quit(
        &self,
        cx: &App,
    ) -> impl Future<Output = ()> + use<> {
        let save = (!self.daemon.is_remote())
            .then(|| {
                let mut inputs = UnsavedInputs {
                    preparing: self.submission_preparations.clone(),
                    steering: self
                        .runtimes
                        .iter()
                        .filter(|(_, runtime)| !runtime.pending_steers.is_empty())
                        .map(|(&id, runtime)| (id, runtime.pending_steers.clone()))
                        .collect(),
                    ..Default::default()
                };
                inputs.capture_submissions(&self.state.sessions);
                if let Some(edit) = &self.message_edit {
                    let text = edit.input.read(cx).content(cx);
                    let original = self
                        .state
                        .sessions
                        .iter()
                        .find(|s| s.id == edit.session_id)
                        .and_then(|s| s.messages.iter().find(|m| m.id == edit.message_id));
                    if original.is_none_or(|m| m.visible_content() != text) {
                        inputs.editing = Some((edit.session_id, edit.message_id, text.to_owned()));
                    }
                }
                inputs.capture_editors(
                    self.state.selected_session,
                    &self.right_panel_file_editors,
                    cx,
                );
                for (&id, parked) in &self.right_panel_session_states {
                    inputs.capture_editors(Some(id), &parked.file_editors, cx);
                }
                inputs
            })
            .filter(|inputs| !inputs.is_empty())
            .map(|inputs| self.store.save_inputs_on_quit(inputs));
        async move {
            if let Some(save) = save
                && let Err(error) = save.await
            {
                launcher_diagnostics::failed("input.recovery_failed", &error);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_unconfirmed_input_survives_the_handoff_from_preparation() {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        session.begin_turn("last input");
        let mut inputs = UnsavedInputs::default();
        inputs
            .preparing
            .insert(session.id, ComposerSubmission::plain("last input".into()));
        inputs.capture_submissions(std::slice::from_ref(&session));
        assert!(inputs.submitted.is_empty());
        inputs.preparing.clear();
        inputs.capture_submissions(std::slice::from_ref(&session));
        assert_eq!(inputs.submitted[&session.id].content, "last input");
        session.mark_active_turn_provider_started();
        let mut confirmed = UnsavedInputs::default();
        confirmed.capture_submissions(&[session]);
        assert!(confirmed.is_empty());
    }
}
