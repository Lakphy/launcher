//! A history entry is committed only after the host validates a destination.
//! Request tokens include the entire listing (query, order, page and owner).
use super::*;

pub(super) enum Load {
    Visit(Option<PathBuf>),
    Back,
    Forward,
    Refresh,
    Search,
    More,
}

#[derive(Default)]
pub(super) struct History {
    pub back: VecDeque<PathBuf>,
    pub forward: Vec<PathBuf>,
}

impl History {
    pub(super) fn commit(&mut self, load: &Load, old: Option<PathBuf>, new: &Path) {
        let Some(old) = old else { return };
        match load {
            Load::Back => {
                self.back.pop_back();
                self.forward.push(old);
            }
            Load::Forward => {
                self.forward.pop();
                self.back.push_back(old);
            }
            Load::Visit(_) if old.as_os_str() != new.as_os_str() => {
                self.forward.clear();
                if self.back.len() == 64 {
                    self.back.pop_front();
                }
                self.back.push_back(old);
            }
            _ => {}
        }
    }
}

#[derive(Default)]
pub(super) struct Location {
    pub parent: Option<PathBuf>,
    pub home: Option<PathBuf>,
    pub root: Option<PathBuf>,
    pub ancestors: Vec<PathBuf>,
    pub places: Vec<PickerPlace>,
    pub relative: Option<PathBuf>,
    pub separator: String,
}

pub(super) struct Page {
    pub path: PathBuf,
    location: Location,
    pub entries: Vec<Item>,
    pub cursor: Option<String>,
    total: Option<usize>,
}

impl Page {
    // Do the metadata formatting on the same worker as the request, never
    // on a frame or once per visible item during scrolling.
    pub(super) fn from_reply(result: WorkspaceResult) -> anyhow::Result<Self> {
        match result {
            WorkspaceResult::PickerPage {
                path,
                parent,
                home,
                filesystem_root,
                entries,
                next_cursor,
                total,
                ancestors,
                places,
                relative,
                separator,
            } => Ok(Self {
                path,
                location: Location {
                    parent,
                    home: Some(home),
                    root: Some(filesystem_root),
                    ancestors,
                    places,
                    relative,
                    separator,
                },
                entries: entries.into_iter().map(Item::new).collect(),
                cursor: next_cursor,
                total: Some(total),
            }),
            WorkspaceResult::DirectoryPage {
                path,
                parent,
                home,
                filesystem_root,
                entries,
                next_cursor,
            } => {
                let mut ancestors = Vec::new();
                ancestors.extend(parent.iter().cloned());
                ancestors.push(path.clone());
                let windows = !filesystem_root.to_string_lossy().starts_with('/');
                Ok(Self {
                    path,
                    location: Location {
                        parent,
                        home: Some(home),
                        root: Some(filesystem_root),
                        ancestors,
                        separator: if windows { "\\" } else { "/" }.into(),
                        ..Default::default()
                    },
                    entries: entries
                        .into_iter()
                        .map(|e| {
                            let kind = e
                                .name
                                .rsplit_once('.')
                                .filter(|(base, _)| !base.is_empty() && !e.is_dir)
                                .map(|(_, ext)| ext.to_ascii_lowercase())
                                .unwrap_or_default();
                            Item::new(PickerEntry {
                                name: e.name,
                                absolute_path: e.absolute_path,
                                is_dir: e.is_dir,
                                is_symlink: false,
                                size: None,
                                modified: None,
                                created: None,
                                kind,
                            })
                        })
                        .collect(),
                    cursor: next_cursor,
                    total: None,
                })
            }
            _ => anyhow::bail!(tr!("file_picker.unsupported")),
        }
    }
}

impl HostPicker {
    fn browse(
        &self,
        path: Option<PathBuf>,
        query: String,
        cursor: Option<String>,
    ) -> WorkspaceOperation {
        let hidden = self.prefs.hidden;
        if self.enhanced {
            WorkspaceOperation::BrowsePicker {
                path,
                query,
                hidden,
                cursor,
                limit: 200,
                sort: self.prefs.sort,
                descending: self.prefs.descending,
                scope: self.scope(),
            }
        } else {
            WorkspaceOperation::BrowseDirectoryPage {
                path,
                query,
                hidden,
                directories_only: false,
                cursor,
                limit: 200,
            }
        }
    }

    fn apply_page(&mut self, load: &Load, page: Page, cx: &mut Context<Launcher>) {
        let more = matches!(load, Load::More);
        self.cursor = page.cursor;
        self.total = page.total;
        if more {
            let old = self.rows.len().div_ceil(self.stride);
            self.rows.extend(page.entries);
            self.list
                .splice(old..old, self.rows.len().div_ceil(self.stride) - old);
            return;
        }
        if matches!(load, Load::Visit(_) | Load::Back | Load::Forward) && !self.query.is_empty() {
            self.query.clear();
            if let Some(fields) = &self.fields {
                // Column promotion can already hold this window. Reset Kit's
                // value and undo history once the event handler releases it.
                let window = fields.window;
                let filter = fields.filter.clone();
                cx.defer(move |cx| {
                    let _ = window.update(cx, |_, window, cx| {
                        filter.update(cx, |input, cx| input.set_value("", window, cx));
                    });
                });
            }
        }
        self.history.commit(load, self.folder.take(), &page.path);
        self.folder = Some(page.path);
        self.initial_target = None;
        self.location = page.location;
        self.rows = page.entries;
        self.thumbnails = Default::default();
        self.selection = Selection::default();
        self.tail = None;
        self.type_select = Default::default();
        self.gallery_scroll = 0.;
        self.quick_look = false;
        self.replace = None;
        self.sheet = None;
        self.reset_list();
    }
}

impl Launcher {
    pub(in crate::app) fn picker_history(&mut self, forward: bool, cx: &mut Context<Self>) {
        if self
            .host_picker
            .as_ref()
            .is_some_and(|p| p.sheet.is_none() && !p.legacy_save() && !p.quick_look)
        {
            self.load_host_page(if forward { Load::Forward } else { Load::Back }, cx);
        }
    }

    pub(super) fn load_host_page(&mut self, load: Load, cx: &mut Context<Self>) {
        let Some(picker) = &self.host_picker else {
            return;
        };
        let more = matches!(load, Load::More);
        if picker.writing
            || picker.legacy_save()
            || (more && (picker.busy || picker.cursor.is_none() || picker.sheet.is_some()))
        {
            return;
        }
        if !self.host_picker_current(cx) {
            return;
        }
        let picker = self.host_picker.as_mut().unwrap();
        let navigating = matches!(load, Load::Visit(_) | Load::Back | Load::Forward);
        let path = match &load {
            Load::Back => picker.history.back.back().cloned(),
            Load::Forward => picker.history.forward.last().cloned(),
            Load::Visit(path) => path.clone(),
            _ => picker
                .folder
                .clone()
                .or_else(|| picker.initial_target.clone()),
        };
        if path.is_none() && matches!(load, Load::Back | Load::Forward | Load::More) {
            return;
        }
        if picker.folder.is_none() {
            // A keystroke can supersede even the very first listing.
            picker.initial_target = path.clone();
        }
        if !more {
            picker.tail = None;
            if !navigating {
                picker.cursor = None;
            }
        }
        let cursor = if more { picker.cursor.take() } else { None };
        let query = if navigating {
            String::new()
        } else {
            picker.query.clone()
        };
        let operation = picker.browse(path, query, cursor);
        let debounce = matches!(load, Load::Search) && !picker.query.is_empty();
        picker.busy = true;
        picker.appending = more;
        picker.error = None;
        let request = Uuid::new_v4();
        picker.request = request;
        let client = WorkspaceClient::new(picker.source.client.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            if debounce {
                cx.background_executor()
                    .timer(Duration::from_millis(140))
                    .await;
                if !this
                    .read_with(cx, |this, _| {
                        this.host_picker
                            .as_ref()
                            .is_some_and(|p| p.request == request)
                    })
                    .unwrap_or(false)
                {
                    return;
                }
            }
            let result = cx
                .background_executor()
                .spawn(async move { client.request(operation).and_then(Page::from_reply) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this
                    .host_picker
                    .as_ref()
                    .is_none_or(|p| p.request != request)
                    || !this.host_picker_current(cx)
                {
                    return;
                }
                let picker = this.host_picker.as_mut().unwrap();
                picker.busy = false;
                picker.appending = false;
                match result {
                    Ok(page) => {
                        let focus = picker.sheet.is_some();
                        picker.apply_page(&load, page, cx);
                        if focus {
                            picker.refocus = true;
                        }
                        if more && let Some(action) = picker.tail.take() {
                            this.picker_tail_action(action, cx);
                        } else if !more {
                            this.picker_selection_changed(cx);
                        }
                    }
                    Err(error) => {
                        picker.tail = None;
                        picker.error = Some(error.to_string());
                        // A failed sort/filter must not show stale rows as
                        // results. A failed visit leaves the old folder usable.
                        if !more && !navigating {
                            picker.rows.clear();
                            picker.thumbnails = Default::default();
                            picker.total = None;
                            picker.selection = Selection::default();
                            picker.reset_list();
                            this.picker_selection_changed(cx);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn picker_tail_action(&mut self, action: TailAction, cx: &mut Context<Self>) {
        let Some(picker) = &mut self.host_picker else {
            return;
        };
        if picker.writing || picker.busy && !picker.appending {
            return;
        }
        if picker.cursor.is_some() || picker.appending {
            picker.tail = Some(action);
            if !picker.appending {
                self.load_host_page(Load::More, cx);
            }
            return;
        }
        if picker.error.is_some() {
            return;
        }
        match action {
            TailAction::End { extend } => self.move_picker_selection("end", extend, cx),
            TailAction::SelectAll => {
                picker.selection.indices = (0..picker.rows.len()).collect();
                picker.selection.lead = picker.selection.indices.last().copied();
                picker.selection.anchor = picker.selection.indices.first().copied();
                self.picker_selection_changed(cx);
            }
        }
    }

    pub(super) fn picker_selection_changed(&mut self, cx: &mut Context<Self>) {
        self.update_picker_preview(cx);
        let Some(picker) = &mut self.host_picker else {
            return;
        };
        picker.child_page = None;
        picker.child_error = None;
        picker.child_request = Uuid::nil();
        cx.notify();
        if picker.prefs.view != View::Columns {
            return;
        }
        let Some(item) = picker.selected_item().filter(|it| it.entry.is_dir) else {
            return;
        };
        let op = picker.browse(Some(item.entry.absolute_path.clone()), String::new(), None);
        let client = WorkspaceClient::new(picker.source.client.clone());
        let request = Uuid::new_v4();
        picker.child_request = request;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(100))
                .await;
            if !this
                .read_with(cx, |this, _| {
                    this.host_picker
                        .as_ref()
                        .is_some_and(|p| p.child_request == request)
                })
                .unwrap_or(false)
            {
                return;
            }
            let result = cx
                .background_executor()
                .spawn(async move { client.request(op).and_then(Page::from_reply) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this
                    .host_picker
                    .as_ref()
                    .is_none_or(|p| p.child_request != request)
                    || !this.host_picker_current(cx)
                {
                    return;
                }
                let picker = this.host_picker.as_mut().unwrap();
                match result {
                    Ok(page) => {
                        picker.child_list.reset_with_uniform_height(
                            page.entries.len(),
                            px(picker.metrics.row_height),
                        );
                        picker.child_page = Some(page);
                    }
                    Err(error) => picker.child_error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    // Promote the actual preview page, including its cursor. Re-fetching it
    // and selecting by index would race a concurrent directory change.
    pub(super) fn promote_picker_column(
        &mut self,
        index: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.host_picker_current(cx) {
            return;
        }
        let picker = self.host_picker.as_mut().unwrap();
        if picker.busy && !picker.appending || picker.writing {
            return;
        }
        let Some(page) = picker.child_page.take() else {
            return;
        };
        picker.request = Uuid::new_v4();
        picker.busy = false;
        picker.appending = false;
        picker.apply_page(&Load::Visit(None), page, cx);
        picker.error = None;
        window.focus(&picker.focus, cx);
        if let Some(index) = index {
            self.select_picker_row(index, false, false, cx);
        } else {
            self.picker_selection_changed(cx);
        }
    }
}
