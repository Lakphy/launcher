use super::*;
use crate::persistence::{ComposerDraft, ComposerDraftAttachment, ComposerDraftKey};

const COMPOSER_DRAFT_SAVE_DELAY: Duration = Duration::from_millis(250);

impl From<&ComposerAttachment> for crate::persistence::ComposerDraftAttachment {
    fn from(attachment: &ComposerAttachment) -> Self {
        Self {
            path: attachment.path.clone(),
            mention: attachment.mention.clone(),
            name: attachment.name.to_string(),
            is_dir: attachment.is_dir,
            is_image: attachment.is_image,
            blob_reference: attachment.blob_reference.clone(),
        }
    }
}

impl From<crate::persistence::ComposerDraftAttachment> for ComposerAttachment {
    fn from(attachment: crate::persistence::ComposerDraftAttachment) -> Self {
        Self {
            path: attachment.path,
            client_preview_image: None,
            mention: attachment.mention,
            name: SharedString::from(attachment.name),
            is_dir: attachment.is_dir,
            is_image: attachment.is_image,
            blob_reference: attachment.blob_reference,
        }
    }
}

impl From<ComposerAttachment> for MessageAttachment {
    fn from(attachment: ComposerAttachment) -> Self {
        Self {
            path: attachment.path,
            mention: attachment.mention,
            name: attachment.name.to_string(),
            is_dir: attachment.is_dir,
            is_image: attachment.is_image,
            blob_reference: attachment.blob_reference,
        }
    }
}

impl From<MessageAttachment> for ComposerAttachment {
    fn from(attachment: MessageAttachment) -> Self {
        Self {
            path: attachment.path,
            client_preview_image: None,
            mention: attachment.mention,
            name: SharedString::from(attachment.name),
            is_dir: attachment.is_dir,
            is_image: attachment.is_image,
            blob_reference: attachment.blob_reference,
        }
    }
}

fn restore_paused_draft(
    drafts: &mut ComposerDrafts,
    session_id: Uuid,
    destination: ComposerDraftKey,
    mut submitted: ComposerDraft,
    editor: Option<(Uuid, ComposerDraft)>,
) {
    let pending = ComposerDraftKey::Session(session_id);
    // While the first turn was pending, edits on that task belonged to the
    // session. A second new task in the same project uses the shared blank
    // draft. In either case the live editor supersedes its debounced copy.
    if let Some((owner, current)) = editor {
        drafts.set(
            if owner == session_id {
                pending
            } else {
                destination
            },
            current,
        );
    }
    let keys = std::iter::once(pending).chain((pending != destination).then_some(destination));
    for key in keys {
        if let Some(later) = drafts.get(key) {
            if !submitted.text.is_empty() && !later.text.is_empty() {
                submitted.text.push_str("\n\n");
            }
            submitted.text.push_str(&later.text);
            submitted.attachments.extend_from_slice(&later.attachments);
        }
    }
    if pending != destination {
        drafts.remove(pending);
    }
    drafts.set(destination, submitted);
}

impl Launcher {
    pub(super) fn selected_composer_draft_key(
        &self,
    ) -> Option<crate::persistence::ComposerDraftKey> {
        self.state
            .selected_session
            .and_then(|selected| {
                self.state
                    .sessions
                    .iter()
                    .find(|session| session.id == selected)
            })
            .map(crate::persistence::ComposerDraftKey::for_session)
    }

    fn current_composer_draft(&self, cx: &App) -> crate::persistence::ComposerDraft {
        crate::persistence::ComposerDraft {
            text: self.composer.read(cx).content(cx).to_owned(),
            attachments: self
                .composer_attachments
                .iter()
                .map(crate::persistence::ComposerDraftAttachment::from)
                .collect(),
        }
    }

    /// Copy the visible composer into its in-memory slot. No I/O happens here;
    /// callers can use this on every real edit and on navigation boundaries.
    pub(super) fn capture_current_composer_draft(&mut self, cx: &App) -> bool {
        let Some(key) = self.selected_composer_draft_key() else {
            return false;
        };
        let draft = self.current_composer_draft(cx);
        self.composer_drafts.set(key, draft)
    }

    pub(super) fn capture_and_save_current_composer_draft(&mut self, cx: &mut Context<Self>) {
        if self.capture_current_composer_draft(cx) {
            self.schedule_composer_draft_save(cx);
        }
    }

    /// A project choice in the composer changes where the current unsent task
    /// will run; it is not ordinary task navigation. Carry its draft into a
    /// blank destination instead of letting session activation clear it.
    pub(super) fn move_composer_draft_after_project_change(
        &mut self,
        source: Option<crate::persistence::ComposerDraftKey>,
        cx: &mut Context<Self>,
    ) {
        let Some(source) = source else {
            return;
        };
        let Some(destination) = self.selected_composer_draft_key() else {
            return;
        };
        if self.composer_drafts.move_to_empty(source, destination) {
            self.restore_selected_composer_draft(cx);
            self.schedule_composer_draft_save(cx);
        }
    }

    pub(super) fn select_project_from_composer(
        &mut self,
        project_id: Uuid,
        cx: &mut Context<Self>,
    ) {
        let source = self.selected_composer_draft_key();
        self.select_project(project_id, cx);
        self.move_composer_draft_after_project_change(source, cx);
    }

    /// Submission consumes the active draft before a blank session gains a
    /// durable session identity, so its project-scoped text cannot reappear
    /// the next time the user opens New Task.
    pub(super) fn discard_current_composer_draft(&mut self, cx: &mut Context<Self>) {
        let Some(key) = self.selected_composer_draft_key() else {
            return;
        };
        if self.composer_drafts.remove(key) {
            self.schedule_composer_draft_save(cx);
        }
    }

    pub(super) fn remove_composer_draft(
        &mut self,
        key: crate::persistence::ComposerDraftKey,
        cx: &mut Context<Self>,
    ) {
        if self.composer_drafts.remove(key) {
            self.schedule_composer_draft_save(cx);
        }
    }

    /// Replace the global input entity with the newly selected task's draft.
    /// The lookup is entirely in memory; attachments carry their cached file
    /// metadata so a session switch never stats their paths.
    pub(super) fn restore_selected_composer_draft(&mut self, cx: &mut Context<Self>) {
        let draft = self
            .selected_composer_draft_key()
            .and_then(|key| self.composer_drafts.get(key))
            .cloned()
            .unwrap_or_default();
        self.composer_attachments = draft
            .attachments
            .into_iter()
            .map(ComposerAttachment::from)
            .collect();
        self.composer
            .update(cx, |input, cx| input.set_content(draft.text, cx));
        cx.notify();
    }

    /// A preflight warning can arrive after typing resumed or the user
    /// selected another task. Restore to the original draft, not the new UI.
    pub(super) fn restore_paused_submission(
        &mut self,
        session_id: Uuid,
        submission: ComposerSubmission,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.state.sessions.iter().find(|s| s.id == session_id) else {
            return;
        };
        // Unwinding a first turn changes its key back to the project draft.
        let key = ComposerDraftKey::for_session(session);
        let editing = self.selected_composer_draft_key() == Some(key);
        let editor = self
            .state
            .selected_session
            .filter(|_| editing)
            .map(|owner| (owner, self.current_composer_draft(cx)));
        let submitted = ComposerDraft {
            text: submission.display_content.unwrap_or(submission.prompt),
            attachments: submission
                .attachments
                .into_iter()
                .map(ComposerAttachment::from)
                .map(|item| ComposerDraftAttachment::from(&item))
                .collect(),
        };
        restore_paused_draft(
            &mut self.composer_drafts,
            session_id,
            key,
            submitted,
            editor,
        );
        if editing {
            self.restore_selected_composer_draft(cx);
        }
        self.schedule_composer_draft_save(cx);
    }

    /// Debounce disk traffic while keeping serialization and filesystem I/O on
    /// the background executor. Generation checks also make detached timers
    /// and out-of-order writes harmless.
    pub(super) fn schedule_composer_draft_save(&mut self, cx: &mut Context<Self>) {
        self.composer_draft_save_generation = self.composer_draft_save_generation.saturating_add(1);
        let generation = self.composer_draft_save_generation;
        cx.spawn(async move |launcher, cx| {
            cx.background_executor()
                .timer(COMPOSER_DRAFT_SAVE_DELAY)
                .await;
            let Some((store, drafts)) = launcher
                .update(cx, |launcher, cx| {
                    if launcher.composer_draft_save_generation != generation {
                        return None;
                    }
                    launcher.capture_current_composer_draft(cx);
                    Some((
                        launcher.composer_draft_store.clone(),
                        launcher.composer_drafts.clone(),
                    ))
                })
                .ok()
                .flatten()
            else {
                return;
            };
            let result = cx
                .background_executor()
                .spawn(async move { store.save(drafts, generation) })
                .await;
            if let Err(error) = result {
                let _ = launcher.update(cx, |launcher, cx| {
                    launcher.show_toast(tr!("errors.save_local_state", error = error));
                    cx.notify();
                });
            }
        })
        .detach();
    }
}

#[cfg(test)]
mod paused_draft_tests {
    use super::*;

    fn draft(text: &str) -> ComposerDraft {
        ComposerDraft {
            text: text.into(),
            attachments: vec![ComposerDraftAttachment {
                path: text.into(),
                mention: text.into(),
                name: text.into(),
                is_dir: false,
                is_image: false,
                blob_reference: Some(text.into()),
            }],
        }
    }

    #[test]
    fn paused_first_turn_keeps_the_follow_up_and_another_new_task_in_the_same_project() {
        let mut drafts = ComposerDrafts::default();
        let original = Uuid::new_v4();
        let pending = ComposerDraftKey::Session(original);
        let blank = ComposerDraftKey::NewSession(Uuid::new_v4());
        drafts.set(pending, draft("follow-up"));
        drafts.set(blank, draft("old copy"));
        restore_paused_draft(
            &mut drafts,
            original,
            blank,
            draft("unsent"),
            Some((Uuid::new_v4(), draft("new task"))),
        );
        assert!(drafts.get(pending).is_none());
        let restored = drafts.get(blank).unwrap();
        assert_eq!(restored.text, "unsent\n\nfollow-up\n\nnew task");
        assert_eq!(
            restored
                .attachments
                .iter()
                .filter_map(|item| item.blob_reference.as_deref())
                .collect::<Vec<_>>(),
            ["unsent", "follow-up", "new task"],
        );
    }

    #[test]
    fn paused_existing_task_reads_the_current_editor_only_once() {
        let mut drafts = ComposerDrafts::default();
        let original = Uuid::new_v4();
        let key = ComposerDraftKey::Session(original);
        drafts.set(key, draft("old copy"));
        restore_paused_draft(
            &mut drafts,
            original,
            key,
            draft("unsent"),
            Some((original, draft("new"))),
        );
        assert_eq!(drafts.get(key).unwrap().text, "unsent\n\nnew");
        assert_eq!(drafts.get(key).unwrap().attachments.len(), 2);
    }
}
