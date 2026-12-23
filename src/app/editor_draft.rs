//! One ordered writer per open editor. It also follows dirty editors parked
//! in another task. A discovered draft is never adopted without a user action.
use super::*;
use launcher_client::{DaemonClient, EditorDraft, WorkspaceClient};

#[derive(Clone)]
pub(super) struct DraftWriter(Rc<RefCell<Writer>>);

struct Writer {
    client: DaemonClient,
    root: PathBuf,
    path: PathBuf,
    revision: Option<Uuid>,
    available: Option<EditorDraft>,
    pending: Option<(String, Option<Entity<TextInput>>)>,
    debounce: Option<gpui::Task<()>>,
    busy: bool,
    failed: bool,
}

impl DraftWriter {
    pub(super) fn new(
        client: DaemonClient,
        root: PathBuf,
        path: PathBuf,
        cx: &mut Context<Launcher>,
    ) -> Option<Self> {
        let workspace = WorkspaceClient::new(client.clone());
        if !workspace.supports_editor_drafts() {
            return None;
        }
        let draft = Self(Rc::new(RefCell::new(Writer {
            client,
            root: root.clone(),
            path: path.clone(),
            revision: None,
            available: None,
            pending: None,
            debounce: None,
            busy: true,
            failed: false,
        })));
        let owner = draft.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { workspace.read_editor_draft(&root, &path) })
                .await;
            let _ = this.update(cx, |_, cx| {
                let mut writer = owner.0.borrow_mut();
                writer.busy = false;
                match result {
                    Ok(Some(remote)) => {
                        if writer.pending.as_ref().is_some_and(|(version, state)| {
                            version == &remote.base_version
                                && state
                                    .as_ref()
                                    .is_some_and(|state| state.read(cx).content() == remote.content)
                        }) {
                            writer.revision = Some(remote.revision);
                        } else {
                            writer.available = Some(remote);
                        }
                    }
                    Ok(None) => {}
                    Err(_) => writer.failed = true,
                }
                drop(writer);
                owner.flush(cx);
                cx.notify();
            });
        })
        .detach();
        Some(draft)
    }

    pub(super) fn matches(&self, client: &DaemonClient, root: &Path) -> bool {
        let writer = self.0.borrow();
        writer.client.same_connection(client) && writer.root == root
    }

    fn schedule(
        &self,
        version: String,
        state: Option<Entity<TextInput>>,
        immediate: bool,
        cx: &mut Context<Launcher>,
    ) {
        let mut writer = self.0.borrow_mut();
        writer.pending = Some((version, state));
        writer.debounce = None;
        if immediate {
            drop(writer);
            self.flush(cx);
            return;
        }
        let owner = Rc::downgrade(&self.0);
        writer.debounce = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(650))
                .await;
            let _ = this.update(cx, |_, cx| {
                if let Some(owner) = owner.upgrade() {
                    if let Some(task) = owner.borrow_mut().debounce.take() {
                        task.detach();
                    }
                    Self(owner).flush(cx);
                }
            });
        }));
    }

    fn flush(&self, cx: &mut Context<Launcher>) {
        let mut writer = self.0.borrow_mut();
        if writer.failed || writer.busy || writer.available.is_some() || writer.debounce.is_some() {
            return;
        }
        let Some((version, state)) = writer.pending.take() else {
            return;
        };
        let revision = writer.revision;
        if state.is_none() && revision.is_none() {
            return;
        }
        // Snapshot text only once after the quiet period, never per keypress.
        let content = state.map(|state| state.read(cx).content().to_owned());
        let workspace = WorkspaceClient::new(writer.client.clone());
        let root = writer.root.clone();
        let path = writer.path.clone();
        writer.busy = true;
        drop(writer);
        let owner = self.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    workspace.put_editor_draft(&root, &path, revision, version, content)
                })
                .await;
            let _ = this.update(cx, |_, cx| {
                let mut writer = owner.0.borrow_mut();
                writer.busy = false;
                match result {
                    Ok(draft) => writer.revision = draft.map(|d| d.revision),
                    Err(_) => writer.failed = true,
                }
                drop(writer);
                owner.flush(cx);
                cx.notify();
            });
        })
        .detach();
    }
}

// A supervised restart preserves the managed instance id. With a legacy
// daemon there is no stable host identity, only the current worker epoch.
fn same_file_host(
    original: (Option<Uuid>, Option<Uuid>),
    current: (Option<Uuid>, Option<Uuid>),
) -> bool {
    match (original.0, current.0) {
        (Some(a), Some(b)) => a == b,
        (None, None) => original.1.is_some() && original.1 == current.1,
        _ => false,
    }
}

impl RightPanelFileEditor {
    pub(super) fn belongs_to(&self, current: &DaemonClient) -> bool {
        self.source.as_ref().is_some_and(|source| {
            let identity = |client: &DaemonClient| {
                let info = client.daemon_info();
                (info.instance_id, info.epoch)
            };
            source.same_connection(current) || same_file_host(identity(source), identity(current))
        })
    }

    pub(super) fn sync_draft(&self, immediate: bool, cx: &mut Context<Launcher>) {
        if let (Some(writer), Some(version)) = (&self.draft, &self.version) {
            writer.schedule(
                version.clone(),
                self.dirty.then(|| self.state.clone()),
                immediate,
                cx,
            );
        }
    }

    pub(super) fn discard_local_draft(&self, cx: &mut Context<Launcher>) {
        if let (Some(writer), Some(version)) = (&self.draft, &self.version) {
            writer.schedule(version.clone(), None, true, cx);
        }
    }
}

impl Launcher {
    /// Called once on a new authenticated connection, outside render. Clean
    /// files must be read again. Rebind pending edits only to their own host.
    pub(super) fn reconnect_editor_drafts(
        &mut self,
        client: &DaemonClient,
        cx: &mut Context<Self>,
    ) {
        let mut reconnect = |editors: &mut HashMap<String, RightPanelFileEditor>| {
            editors.retain(|path, editor| {
                if !editor.dirty {
                    return false;
                }
                if editor.belongs_to(client)
                    && let Some(root) = editor.workspace.clone()
                {
                    editor.host_changed = false;
                    let editable = editor.version.is_some()
                        && client
                            .daemon_info()
                            .capabilities
                            .iter()
                            .any(|c| c == "versionedFiles");
                    editor
                        .state
                        .update(cx, |state, _| state.set_read_only(!editable));
                    editor.source = Some(client.clone());
                    editor.draft = DraftWriter::new(client.clone(), root, path.as_str().into(), cx);
                    editor.sync_draft(true, cx);
                } else {
                    editor.host_changed = true;
                    editor.draft = None;
                    editor
                        .state
                        .update(cx, |state, _| state.set_read_only(true));
                }
                true
            });
        };
        reconnect(&mut self.right_panel_file_editors);
        for panel in self.right_panel_session_states.values_mut() {
            reconnect(&mut panel.file_editors);
        }
        self.host_picker = None;
        self.host_navigation = self.host_navigation.wrapping_add(1);
        self.host_location = None;
        self.host_source = None;
    }

    fn restore_host_draft(&mut self, path: &str, cx: &mut Context<Self>) {
        let Some(editor) = self.right_panel_file_editors.get_mut(path) else {
            return;
        };
        if editor.dirty || editor.reading {
            return;
        }
        let Some(draft) = &editor.draft else {
            return;
        };
        let mut writer = draft.0.borrow_mut();
        if !writer.client.same_connection(&self.daemon.client()) || writer.client.is_disconnected()
        {
            return;
        }
        let Some(remote) = writer.available.take() else {
            return;
        };
        writer.revision = Some(remote.revision);
        writer.pending = None;
        drop(writer);
        if editor.disk_content == remote.content {
            editor.discard_local_draft(cx);
        } else {
            // The draft's base guards the *file* save, even if the file was
            // modified by another device after this draft was stored.
            editor.version = Some(remote.base_version);
            editor.dirty = true;
            editor
                .state
                .update(cx, |input, cx| input.set_content(remote.content, cx));
            if let Some(session) = self.state.selected_session {
                self.host_source = Some((session, path.to_owned()));
            }
        }
        cx.notify();
    }

    fn retry_host_draft(&mut self, path: &str, cx: &mut Context<Self>) {
        let Some(root) = self.selected_workspace_path().map(Path::to_owned) else {
            return;
        };
        let Some(editor) = self.right_panel_file_editors.get_mut(path) else {
            return;
        };
        let client = self.daemon.client();
        if editor.workspace.as_ref() != Some(&root)
            || !editor.belongs_to(&client)
            || client.is_disconnected()
        {
            return;
        }
        editor.draft = DraftWriter::new(client, root, path.into(), cx);
        if editor.dirty {
            editor.sync_draft(false, cx);
        }
        cx.notify();
    }

    pub(super) fn editor_draft_notice(&self, path: &str, cx: &mut Context<Self>) -> Option<Div> {
        let editor = self.right_panel_file_editors.get(path)?;
        if editor.host_changed || editor.workspace.as_deref() != self.selected_workspace_path() {
            return Some(
                div()
                    .px(px(12.))
                    .py(px(5.))
                    .child(tr!("files.workspace_changed")),
            );
        }
        let draft = editor.draft.clone()?;
        let writer = draft.0.borrow();
        let theme = Theme::current(cx);
        let mut bar = div()
            .w_full()
            .flex()
            .items_center()
            .gap(px(6.))
            .px(px(12.))
            .py(px(5.))
            .bg(theme.inset)
            .text_color(theme.text_secondary)
            .text_size(tokens::font::subhead());
        let name = path.to_owned();
        if writer.failed || writer.client.is_disconnected() {
            return Some(
                bar.child(tr!("files.draft_failed")).child(
                    button(
                        "draft-retry",
                        ButtonVariant::Secondary,
                        ButtonSize::Sm,
                        false,
                        &theme,
                    )
                    .child(tr!("common.retry"))
                    .on_activation(cx, move |this, _, cx| this.retry_host_draft(&name, cx)),
                ),
            );
        }
        if let Some(remote) = &writer.available {
            let message = if editor.version.as_ref() == Some(&remote.base_version) {
                tr!("files.draft_available")
            } else {
                tr!("files.draft_conflict")
            };
            let disabled = editor.dirty || editor.reading;
            let id = remote.revision;
            let handle = draft.clone();
            bar = bar
                .child(div().flex_1().min_w_0().child(message))
                .child(
                    button(
                        "draft-restore",
                        ButtonVariant::Secondary,
                        ButtonSize::Sm,
                        disabled,
                        &theme,
                    )
                    .child(tr!("files.draft_restore"))
                    .on_activation(cx, move |this, _, cx| this.restore_host_draft(&name, cx)),
                )
                .child(
                    button(
                        "draft-discard",
                        ButtonVariant::Ghost,
                        ButtonSize::Sm,
                        false,
                        &theme,
                    )
                    .child(tr!("files.draft_discard"))
                    .on_activation(cx, move |_, window, cx| {
                        let decision = window.prompt(
                            gpui::PromptLevel::Warning,
                            &tr!("files.draft_confirm_discard"),
                            None,
                            &[
                                gpui::PromptButton::cancel(tr!("common.cancel")),
                                gpui::PromptButton::new(tr!("files.draft_discard")),
                            ],
                            cx,
                        );
                        let draft = handle.clone();
                        cx.spawn(async move |this, cx| {
                            if decision.await != Ok(1) {
                                return;
                            }
                            let _ = this.update(cx, |this, cx| {
                                let mut writer = draft.0.borrow_mut();
                                if !writer.client.same_connection(&this.daemon.client())
                                    || writer.client.is_disconnected()
                                {
                                    return;
                                }
                                if writer
                                    .available
                                    .as_ref()
                                    .is_none_or(|remote| remote.revision != id)
                                {
                                    return;
                                }
                                let remote = writer.available.take().unwrap();
                                writer.revision = Some(id);
                                writer.debounce = None;
                                writer.pending.get_or_insert((remote.base_version, None));
                                drop(writer);
                                draft.flush(cx);
                                cx.notify();
                            });
                        })
                        .detach();
                    }),
                );
            return Some(bar);
        }
        (editor.dirty && writer.revision.is_some() && !writer.busy && writer.pending.is_none())
            .then(|| bar.child(tr!("files.draft_saved")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching_paths_and_versions_do_not_identify_a_host_after_reconnect() {
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let next = Uuid::new_v4();
        assert!(same_file_host(
            (Some(a), Some(epoch)),
            (Some(a), Some(next))
        ));
        assert!(!same_file_host(
            (Some(a), Some(epoch)),
            (Some(b), Some(epoch))
        ));
        assert!(!same_file_host((Some(a), Some(epoch)), (None, Some(epoch))));
        assert!(same_file_host((None, Some(epoch)), (None, Some(epoch))));
        assert!(!same_file_host((None, Some(epoch)), (None, Some(next))));
        assert!(!same_file_host((None, None), (None, None)));
    }
}
