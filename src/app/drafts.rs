use super::*;
use crate::persistence::{ComposerDraft, ComposerDraftAttachment, ComposerDraftKey};

const COMPOSER_DRAFT_SAVE_DELAY: Duration = Duration::from_millis(250);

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
            let offset = submitted.text.encode_utf16().count();
            submitted.text.push_str(&later.text);
            submitted
                .attachments
                .extend(later.attachments.iter().cloned().map(|mut item| {
                    if let Some(tag) = &mut item.tag {
                        tag.start += offset;
                        tag.end += offset;
                    }
                    item
                }));
        }
    }
    if pending != destination {
        drafts.remove(pending);
    }
    drafts.set(destination, submitted);
}

fn finish_draft_path(
    draft: &mut ComposerDraft,
    id: &str,
    item: Option<ComposerDraftAttachment>,
) -> bool {
    let Some(index) = draft.attachments.iter().position(|a| {
        a.tag.as_ref().is_some_and(|t| {
            t.id == id && t.source == launcher_client::attachments::PathSource::Pending
        })
    }) else {
        return false;
    };
    let start = draft.attachments[index].tag.as_ref().unwrap().start;
    let mut offset = 0;
    let Some((pos, _)) = draft.text.char_indices().find(|(_, c)| {
        let matches = offset == start && *c == '\u{fffc}';
        offset += c.len_utf16();
        matches
    }) else {
        return false;
    };
    let replacement = item
        .as_ref()
        .and_then(|item| item.path.to_str())
        .unwrap_or_default();
    let length = replacement.encode_utf16().count();
    draft
        .text
        .replace_range(pos..pos + '\u{fffc}'.len_utf8(), replacement);
    for next in &mut draft.attachments[index + 1..] {
        if let Some(tag) = &mut next.tag {
            tag.start = tag.start.saturating_sub(1).saturating_add(length);
            tag.end = tag.end.saturating_sub(1).saturating_add(length);
        }
    }
    if let Some(mut item) = item {
        let tag = item.tag.as_mut().expect("resolved path");
        tag.start = start;
        tag.end = start + length;
        draft.attachments[index] = item;
    } else {
        draft.attachments.remove(index);
    }
    true
}

impl Launcher {
    pub(super) fn selected_composer_draft_key(
        &self,
    ) -> Option<crate::persistence::ComposerDraftKey> {
        self.server
            .state
            .selected_session
            .and_then(|selected| {
                self.server
                    .state
                    .sessions
                    .iter()
                    .find(|session| session.id == selected)
            })
            .map(crate::persistence::ComposerDraftKey::for_session)
    }

    fn current_composer_draft(&self, cx: &App) -> crate::persistence::ComposerDraft {
        self.composer.read(cx).path_draft(cx)
    }

    pub(super) fn cancel_removed_paths(&mut self, cx: &mut Context<Self>) {
        if self.server.path_uploads.is_empty() {
            return;
        }
        let current = self.current_composer_draft(cx);
        let key = self.selected_composer_draft_key();
        let mut removed = Vec::new();
        self.server.path_uploads.retain(|id, cancelled| {
            let present = |draft: &ComposerDraft| {
                draft
                    .attachments
                    .iter()
                    .any(|item| item.tag.as_ref().is_some_and(|tag| tag.id == *id))
            };
            let keep = present(&current)
                || self
                    .server
                    .composer_drafts
                    .sessions
                    .iter()
                    .any(|(k, d)| Some(ComposerDraftKey::Session(*k)) != key && present(d))
                || self
                    .server
                    .composer_drafts
                    .new_sessions
                    .iter()
                    .any(|(k, d)| Some(ComposerDraftKey::NewSession(*k)) != key && present(d));
            if !keep {
                cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
                removed.push(id.clone());
            }
            keep
        });
        if !removed.is_empty() {
            self.composer
                .update(cx, |input, cx| input.forget_cancelled_paths(&removed, cx));
        }
    }

    /// A project switch may have moved a blank draft while the transfer
    /// was running. Resolve the placeholder identity, never a stale offset.
    pub(super) fn complete_path(
        &mut self,
        id: &str,
        item: Option<ComposerDraftAttachment>,
        cx: &mut Context<Self>,
    ) {
        let present = |draft: &ComposerDraft| {
            draft.attachments.iter().any(|a| {
                a.tag.as_ref().is_some_and(|t| {
                    t.id == id && t.source == launcher_client::attachments::PathSource::Pending
                })
            })
        };
        if present(&self.current_composer_draft(cx)) {
            self.composer.update(cx, |input, cx| match item {
                Some(item) => input.resolve_path(id, item, cx),
                None => input.remove_path(id, cx),
            });
            return;
        }
        let selected = self.selected_composer_draft_key();
        let key = self
            .server
            .composer_drafts
            .sessions
            .keys()
            .copied()
            .map(ComposerDraftKey::Session)
            .chain(
                self.server
                    .composer_drafts
                    .new_sessions
                    .keys()
                    .copied()
                    .map(ComposerDraftKey::NewSession),
            )
            .find(|key| {
                Some(*key) != selected && self.server.composer_drafts.get(*key).is_some_and(present)
            });
        if let Some(key) = key
            && let Some(mut draft) = self.server.composer_drafts.get(key).cloned()
            && finish_draft_path(&mut draft, id, item)
        {
            self.server.composer_drafts.set(key, draft);
            self.schedule_composer_draft_save(cx);
        }
    }

    /// Copy the visible composer into its in-memory slot. No I/O happens here;
    /// callers can use this on every real edit and on navigation boundaries.
    pub(super) fn capture_current_composer_draft(&mut self, cx: &App) -> bool {
        let Some(key) = self.selected_composer_draft_key() else {
            return false;
        };
        let draft = self.current_composer_draft(cx);
        self.server.composer_drafts.set(key, draft)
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
        if self
            .server
            .composer_drafts
            .move_to_empty(source, destination)
        {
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
        if self.server.composer_drafts.remove(key) {
            self.schedule_composer_draft_save(cx);
        }
    }

    pub(super) fn remove_composer_draft(
        &mut self,
        key: crate::persistence::ComposerDraftKey,
        cx: &mut Context<Self>,
    ) {
        if self.server.composer_drafts.remove(key) {
            self.schedule_composer_draft_save(cx);
        }
    }

    /// Replace the global input entity with the newly selected task's draft.
    /// The lookup is entirely in memory; attachments carry their cached file
    /// metadata so a session switch never stats their paths.
    pub(super) fn restore_selected_composer_draft(&mut self, cx: &mut Context<Self>) {
        let draft = self
            .selected_composer_draft_key()
            .and_then(|key| self.server.composer_drafts.get(key))
            .cloned()
            .unwrap_or_default();
        self.composer
            .update(cx, |input, cx| input.set_path_draft(draft, cx));
        self.prepare_file_mentions(cx);
        self.sync_composer_semantic_tags(cx);
        cx.notify();
    }

    /// Workspace setup can fail after typing resumed or the user selected
    /// another task. Merge the submission back into its original draft.
    pub(super) fn restore_paused_submission(
        &mut self,
        session_id: Uuid,
        submission: ComposerSubmission,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self
            .server
            .state
            .sessions
            .iter()
            .find(|s| s.id == session_id)
        else {
            return;
        };
        // Unwinding a first turn changes its key back to the project draft.
        let key = ComposerDraftKey::for_session(session);
        let editing = self.selected_composer_draft_key() == Some(key);
        let editor = self
            .server
            .state
            .selected_session
            .filter(|_| editing)
            .map(|owner| (owner, self.current_composer_draft(cx)));
        let submitted = ComposerDraft {
            text: submission.display_content.unwrap_or(submission.prompt),
            attachments: submission
                .attachments
                .into_iter()
                .map(ComposerDraftAttachment::from)
                .collect(),
        };
        restore_paused_draft(
            &mut self.server.composer_drafts,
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
        let generation = self.server.next_draft_generation();
        cx.spawn(async move |launcher, cx| {
            cx.background_executor()
                .timer(COMPOSER_DRAFT_SAVE_DELAY)
                .await;
            let Some(write) = launcher
                .update(cx, |launcher, cx| {
                    if launcher.server.composer_draft_save_generation != generation {
                        return None;
                    }
                    launcher.capture_current_composer_draft(cx);
                    Some(launcher.server.draft_write())
                })
                .ok()
                .flatten()
            else {
                return;
            };
            let result = cx.background_executor().spawn(async move { write() }).await;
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
                tag: None,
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
