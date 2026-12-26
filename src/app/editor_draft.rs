//! One ordered writer per open editor. It also follows dirty editors parked
//! in another task. A discovered draft is never adopted without a user action.
use super::*;
use launcher_client::{DaemonClient, EditorDraft, WorkspaceClient, profiles::ServerKey};
use server::Connection;

/// Quit checks outlive tab switches and clean editor eviction. Keep receipts
/// on the asynchronous writes themselves so cancellation releases them too.
#[derive(Clone, Default)]
pub(super) struct EditorActivity(Rc<Activity>);

#[derive(Default)]
struct Activity {
    generation: Cell<u64>,
    writes: Cell<usize>,
}

#[must_use]
pub(super) struct EditorWrite(Rc<Activity>);

impl EditorActivity {
    pub(super) fn generation(&self) -> u64 {
        self.0.generation.get()
    }

    pub(super) fn changed(&self) {
        self.0.generation.set(self.generation().wrapping_add(1));
    }

    pub(super) fn pending(&self) -> bool {
        self.0.writes.get() != 0
    }

    pub(super) fn begin_write(&self) -> EditorWrite {
        self.0.writes.set(self.0.writes.get() + 1);
        EditorWrite(self.0.clone())
    }
}

impl Drop for EditorWrite {
    fn drop(&mut self) {
        self.0.writes.set(self.0.writes.get() - 1);
    }
}

#[derive(Clone)]
pub(super) struct DraftWriter(Rc<RefCell<Writer>>);

struct Writer {
    source: Connection,
    activity: EditorActivity,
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
        source: Connection,
        activity: &EditorActivity,
        root: PathBuf,
        path: PathBuf,
        cx: &mut Context<Launcher>,
    ) -> Option<Self> {
        let workspace = WorkspaceClient::new(source.client.clone());
        if !workspace.supports_editor_drafts() {
            return None;
        }
        let draft = Self(Rc::new(RefCell::new(Writer {
            source,
            activity: activity.clone(),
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
            let _ = this.update(cx, |this, cx| {
                let mut writer = owner.0.borrow_mut();
                if !this.server.accepts(&writer.source) {
                    return;
                }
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

    pub(super) fn matches(&self, source: &Connection, root: &Path) -> bool {
        let writer = self.0.borrow();
        writer.source.key() == source.key()
            && writer.source.client.same_connection(&source.client)
            && writer.root == root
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
            let _ = this.update(cx, |this, cx| {
                if let Some(owner) = owner.upgrade() {
                    if !this.server.accepts(&owner.borrow().source) {
                        return;
                    }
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
        if writer.failed
            || writer.busy
            || writer.available.is_some()
            || writer.debounce.is_some()
            || writer.source.client.is_disconnected()
        {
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
        let workspace = WorkspaceClient::new(writer.source.client.clone());
        let root = writer.root.clone();
        let path = writer.path.clone();
        writer.busy = true;
        let write = writer.activity.begin_write();
        drop(writer);
        let owner = self.clone();
        cx.spawn(async move |this, cx| {
            let _write = write;
            let result = cx
                .background_executor()
                .spawn(async move {
                    workspace.put_editor_draft(&root, &path, revision, version, content)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let mut writer = owner.0.borrow_mut();
                if !this.server.accepts(&writer.source) {
                    return;
                }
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

// Only reconnect may transfer dirty text to another socket. A server with
// a replacement database is a different host even at the same endpoint.
#[derive(Clone, Copy)]
struct FileHost {
    server: ServerKey,
    store: Option<Uuid>,
    instance: Option<Uuid>,
    epoch: Option<Uuid>,
}

impl FileHost {
    fn from_connection(source: &Connection) -> Self {
        let info = source.client.daemon_info();
        Self {
            server: source.key(),
            store: info.store_id,
            instance: info.instance_id,
            epoch: info.epoch,
        }
    }

    fn can_resume(self, current: Self) -> bool {
        if self.server != current.server || self.instance != current.instance {
            return false;
        }
        if let Some(store) = self.store {
            return !store.is_nil() && Some(store) == current.store;
        }
        // Legacy managed instances survive a worker restart. A standalone
        // legacy daemon only proves continuity within an authenticated epoch.
        self.instance.is_some_and(|id| !id.is_nil())
            || self
                .epoch
                .is_some_and(|epoch| !epoch.is_nil() && Some(epoch) == current.epoch)
    }
}

impl Connection {
    /// This weaker, durable identity is only for an explicit rebind. Normal
    /// reads and save acknowledgements always require the original socket.
    pub(super) fn can_resume_editor(&self, previous: &Self) -> bool {
        !self.client.is_disconnected()
            && FileHost::from_connection(previous).can_resume(FileHost::from_connection(self))
    }
}

impl RightPanelFileEditor {
    pub(super) fn on_connection(&self, current: &Connection) -> bool {
        self.source.as_ref().is_some_and(|source| {
            source.key() == current.key() && source.client.same_connection(&current.client)
        })
    }

    pub(super) fn writable(&self, server: &server::ServerContext, root: Option<&Path>) -> bool {
        self.version.is_some()
            && !self.host_changed
            && self.workspace.as_deref() == root
            && self.on_connection(&server.applied_connection())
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
        let connection = self.server.applied_connection();
        if !connection.client.same_connection(client) {
            return;
        }
        let mut reconnect = |editors: &mut HashMap<String, RightPanelFileEditor>| {
            editors.retain(|path, editor| {
                if !editor.dirty {
                    return false;
                }
                // A lost acknowledgement cannot release a queued save against
                // the new socket, or strand the editor in "saving" forever.
                editor.saves.disconnect();
                editor.reading = false;
                editor.read_epoch = editor.read_epoch.wrapping_add(1);
                if editor
                    .source
                    .as_ref()
                    .is_some_and(|old| connection.can_resume_editor(old))
                    && let Some(root) = editor.workspace.clone()
                {
                    let editable = editor.version.is_some()
                        && client
                            .daemon_info()
                            .capabilities
                            .iter()
                            .any(|c| c == "versionedFiles");
                    editor
                        .state
                        .update(cx, |state, _| state.set_read_only(!editable));
                    editor.host_changed = !editable;
                    editor.source = Some(connection.clone());
                    editor.draft = DraftWriter::new(
                        connection.clone(),
                        &self.editor_activity,
                        root,
                        path.as_str().into(),
                        cx,
                    );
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
        for (session, panel) in &mut self.right_panel_session_states {
            if session.server == connection.key() {
                reconnect(&mut panel.file_editors);
                panel.diff_snapshot = None;
                panel.diff_selected_file = None;
                panel.diff_expanded_paths.clear();
            }
        }
        self.host_picker = None;
        self.host_navigation = self.host_navigation.wrapping_add(1);
        self.host_location = None;
        self.host_source = None;
        self.reset_file_search_for_session(cx);
        self.reset_workspace_surfaces(cx);
    }

    fn restore_host_draft(&mut self, path: &str, revision: Uuid, cx: &mut Context<Self>) {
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
        if !self.server.accepts(&writer.source) {
            return;
        }
        let Some(remote) = writer
            .available
            .take_if(|remote| remote.revision == revision)
        else {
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
            self.editor_activity.changed();
            editor
                .state
                .update(cx, |input, cx| input.set_content(remote.content, cx));
            if let Some(session) = self.selected_panel_session() {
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
        let source = self.server.applied_connection();
        if editor.workspace.as_ref() != Some(&root)
            || !editor.on_connection(&source)
            || !self.server.accepts(&source)
        {
            return;
        }
        editor.draft = DraftWriter::new(source, &self.editor_activity, root, path.into(), cx);
        if editor.dirty {
            editor.sync_draft(false, cx);
        }
        cx.notify();
    }

    pub(super) fn editor_draft_notice(&self, path: &str, cx: &mut Context<Self>) -> Option<Div> {
        let editor = self.right_panel_file_editors.get(path)?;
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
        if editor.host_changed || editor.workspace.as_deref() != self.selected_workspace_path() {
            return Some(bar.child(tr!("files.workspace_changed")));
        }
        let draft = editor.draft.clone()?;
        let writer = draft.0.borrow();
        let name = path.to_owned();
        if writer.failed || writer.source.client.is_disconnected() {
            return Some(
                bar.child(tr!("files.draft_failed")).child(
                    button(
                        "draft-retry",
                        ButtonVariant::Secondary,
                        ButtonSize::Sm,
                        false,
                        &theme,
                    )
                    .label(tr!("common.retry"))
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
                    .label(tr!("files.draft_restore"))
                    .on_activation(cx, move |this, _, cx| {
                        this.restore_host_draft(&name, id, cx)
                    }),
                )
                .child(
                    button(
                        "draft-discard",
                        ButtonVariant::Ghost,
                        ButtonSize::Sm,
                        false,
                        &theme,
                    )
                    .label(tr!("files.draft_discard"))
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
                                if !this.server.accepts(&writer.source)
                                    || this.selected_workspace_path() != Some(writer.root.as_path())
                                    || writer
                                        .path
                                        .to_str()
                                        .and_then(|path| this.right_panel_file_editors.get(path))
                                        .and_then(|editor| editor.draft.as_ref())
                                        .is_none_or(|current| !Rc::ptr_eq(&current.0, &draft.0))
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
                                this.editor_activity.changed();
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
    fn pending_writes_outlive_editors_and_are_isolated_per_window() {
        let first = EditorActivity::default();
        let other = EditorActivity::default();
        let generation = first.generation();
        let parked = first.clone();
        let save = first.begin_write();
        let draft = parked.begin_write();
        parked.changed();
        drop(parked);
        drop(save);
        assert!(first.pending());
        assert_ne!(first.generation(), generation);
        assert!(!other.pending());
        assert_eq!(other.generation(), generation);
        drop(draft);
        assert!(!first.pending());
    }

    #[test]
    fn matching_paths_and_versions_do_not_identify_a_host_after_reconnect() {
        let server = ServerKey::new();
        let original = FileHost {
            server,
            store: Some(Uuid::new_v4()),
            instance: None,
            epoch: Some(Uuid::new_v4()),
        };
        let restarted = FileHost {
            epoch: Some(Uuid::new_v4()),
            ..original
        };
        assert!(original.can_resume(restarted));
        assert!(!original.can_resume(FileHost {
            server: ServerKey::new(),
            ..original
        }));
        assert!(!original.can_resume(FileHost {
            store: Some(Uuid::new_v4()),
            ..original
        }));
        assert!(!original.can_resume(FileHost {
            store: None,
            ..original
        }));
        assert!(!original.can_resume(FileHost {
            instance: Some(Uuid::new_v4()),
            ..original
        }));
        let legacy = FileHost {
            store: None,
            ..original
        };
        assert!(legacy.can_resume(legacy));
        assert!(!legacy.can_resume(FileHost {
            epoch: restarted.epoch,
            ..legacy
        }));
        let managed = FileHost {
            instance: Some(Uuid::new_v4()),
            ..legacy
        };
        assert!(managed.can_resume(FileHost {
            epoch: restarted.epoch,
            ..managed
        }));
        assert!(!managed.can_resume(FileHost {
            instance: Some(Uuid::new_v4()),
            ..managed
        }));
        let unknown = FileHost {
            epoch: None,
            ..legacy
        };
        assert!(!unknown.can_resume(unknown));
    }
}
