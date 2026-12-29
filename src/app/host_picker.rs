//! All filesystem decisions belong to the daemon. In particular the desktop
//! never enumerates a path, even if the daemon happens to run on this Mac.
use super::*;
use launcher_client::workspace::{PickerEntry, PickerPlace, PickerSort};
use launcher_client::{WorkspaceClient, WorkspaceOperation, WorkspaceResult};
use std::collections::BTreeSet;

mod interaction;
mod listing;
mod presentation;
mod preview;
mod rows;
#[cfg(test)]
mod tests;
mod thumbnails;
mod view;

use listing::{Load, Page};
use presentation::Item;
use view::Metrics;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HostPickerMode {
    Directory,
    Attachment,
    File,
    SaveAs,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum View {
    Icons,
    #[default]
    List,
    Columns,
    Gallery,
}

#[derive(Clone, Copy)]
pub(super) struct Preferences {
    view: View,
    sort: PickerSort,
    descending: bool,
    hidden: bool,
    preview: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            view: View::List,
            sort: PickerSort::Name,
            descending: false,
            hidden: false,
            preview: false,
        }
    }
}

#[derive(Default)]
struct Selection {
    indices: BTreeSet<usize>,
    anchor: Option<usize>,
    lead: Option<usize>,
}

impl Selection {
    fn select(&mut self, index: usize, extend: bool, toggle: bool) {
        if extend {
            let start = *self.anchor.get_or_insert(index);
            self.indices = (start.min(index)..=start.max(index)).collect();
        } else {
            self.anchor = Some(index);
            if !toggle {
                self.indices.clear();
            }
            if !self.indices.insert(index) {
                self.indices.remove(&index);
                self.lead = self.indices.last().copied();
                self.anchor = self.lead;
                return;
            }
        }
        self.lead = Some(index);
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Sheet {
    Go,
    NewFolder,
    Replace,
}

/// Operations that apply to the entire directory, including unread pages.
#[derive(Clone, Copy)]
enum TailAction {
    SelectAll,
    End { extend: bool },
}

type Accept = Box<dyn FnMut(&mut Launcher, PathBuf, bool, &mut Context<Launcher>)>;

struct Fields {
    filter: Entity<gpui_component::input::InputState>,
    window: gpui::AnyWindowHandle,
    name: Entity<TextInput>,
    prompt: Entity<TextInput>,
    previous: Option<FocusHandle>,
}

pub(super) struct HostPicker {
    mode: HostPickerMode,
    source: server::Connection,
    enhanced: bool,
    session: Option<Uuid>,
    workspace: Option<PathBuf>,
    owner_root: Option<PathBuf>,
    accept: Accept,
    fields: Option<Fields>,
    prefs: Preferences,
    folder: Option<PathBuf>,
    initial_target: Option<PathBuf>,
    location: listing::Location,
    history: listing::History,
    query: String,
    type_select: interaction::TypeSelect,
    gallery_scroll: f32,
    rows: Vec<Item>,
    total: Option<usize>,
    cursor: Option<String>,
    tail: Option<TailAction>,
    selection: Selection,
    metrics: Metrics,
    list: ListState,
    stride: usize,
    scrollbar: Rc<ScrollbarState>,
    child_list: ListState,
    child_scrollbar: Rc<ScrollbarState>,
    child_page: Option<Page>,
    child_request: Uuid,
    child_error: Option<String>,
    preview: preview::Preview,
    thumbnails: thumbnails::Thumbnails,
    quick_look: bool,
    refocus: bool,
    sidebar: bool,
    sidebar_scroll: ScrollHandle,
    sidebar_scrollbar: Rc<ScrollbarState>,
    ancestors_scroll: ScrollHandle,
    ancestors_scrollbar: Rc<ScrollbarState>,
    card_focus: FocusHandle,
    first_focus: FocusHandle,
    focus: FocusHandle,
    cancel_focus: FocusHandle,
    confirm_focus: FocusHandle,
    sheet_cancel: FocusHandle,
    sheet_confirm: FocusHandle,
    sheet: Option<Sheet>,
    busy: bool,
    appending: bool,
    writing: bool,
    request: Uuid,
    error: Option<String>,
    copy: Option<(String, String)>,
    replace: Option<(PathBuf, String)>,
}

impl HostPicker {
    fn save(&self) -> bool {
        self.mode == HostPickerMode::SaveAs
    }

    fn legacy_save(&self) -> bool {
        self.save() && !self.enhanced
    }

    fn scope(&self) -> Option<PathBuf> {
        if self.save() {
            self.workspace.clone()
        } else {
            None
        }
    }

    fn selected_item(&self) -> Option<&Item> {
        self.rows.get(self.selection.lead?)
    }

    fn preview_item(&self) -> Option<&Item> {
        if self.quick_look
            || self.prefs.preview
            || matches!(self.prefs.view, View::Columns | View::Gallery)
        {
            self.selected_item()
        } else {
            None
        }
    }

    fn row_height(&self) -> f32 {
        if self.prefs.view == View::Icons {
            self.metrics.tile_height
        } else {
            self.metrics.row_height
        }
    }

    fn reset_list(&self) {
        self.list.reset_with_uniform_height(
            self.rows.len().div_ceil(self.stride),
            px(self.row_height()),
        );
        if let Some(index) = self.selection.lead {
            self.list.scroll_to_reveal_item(index / self.stride);
        }
    }

    fn restore_focus(&self, window: &mut Window, cx: &mut App) {
        if let Some(previous) = self
            .fields
            .as_ref()
            .and_then(|f| f.previous.as_ref())
            .filter(|f| f.is_rendered(window))
        {
            window.focus(previous, cx);
        }
    }

    fn can_confirm(&self, cx: &App) -> bool {
        if self.writing
            || self.tail.is_some()
            || (self.busy && !self.appending)
            || self.folder.is_none()
        {
            return false;
        }
        match self.mode {
            HostPickerMode::File => self.selected_item().is_some(),
            HostPickerMode::Attachment | HostPickerMode::Directory => {
                self.selected_item().is_some() || (self.query.is_empty() && self.error.is_none())
            }
            HostPickerMode::SaveAs => self
                .fields
                .as_ref()
                .is_some_and(|fields| !fields.name.read(cx).content().is_empty()),
        }
    }
}

impl Launcher {
    pub(super) fn pick_host_path(
        &mut self,
        mode: HostPickerMode,
        workspace: Option<PathBuf>,
        cx: &mut Context<Self>,
        mut callback: impl FnMut(&mut Self, PathBuf, &mut Context<Self>) + 'static,
    ) {
        self.pick_host_path_with_kind(mode, workspace, cx, move |this, path, _is_dir, cx| {
            callback(this, path, cx);
        });
    }

    pub(super) fn pick_host_path_with_kind(
        &mut self,
        mode: HostPickerMode,
        workspace: Option<PathBuf>,
        cx: &mut Context<Self>,
        callback: impl FnMut(&mut Self, PathBuf, bool, &mut Context<Self>) + 'static,
    ) {
        let source = self.server.applied_connection();
        let info = source.client.daemon_info();
        if !info.capabilities.iter().any(|c| c == "hostWorkspace") {
            self.show_warning_toast(tr!("file_picker.unsupported"));
            cx.notify();
            return;
        }
        let enhanced = info.capabilities.iter().any(|c| c == "hostFilePicker");
        let list = ListState::new(0, ListAlignment::Top, px(128.));
        let weak = cx.weak_entity();
        list.set_scroll_handler(move |event, _, cx| {
            if event.visible_range.end.saturating_add(12) >= event.count {
                // ListState is still borrowed by the wheel dispatch.
                let weak = weak.clone();
                cx.defer(move |cx| {
                    let _ = weak.update(cx, |this, cx| this.load_host_page(Load::More, cx));
                });
            }
        });
        self.host_picker = Some(HostPicker {
            mode,
            source,
            enhanced,
            session: self.server.state.selected_session,
            workspace: workspace.clone(),
            owner_root: self.selected_workspace_path().map(Path::to_owned),
            folder: None,
            initial_target: None,
            accept: Box::new(callback),
            location: Default::default(),
            history: Default::default(),
            query: String::new(),
            type_select: Default::default(),
            gallery_scroll: 0.,
            prefs: self.picker_preferences,
            fields: None,
            rows: Vec::new(),
            total: None,
            cursor: None,
            tail: None,
            selection: Default::default(),
            metrics: Metrics::new(px(launcher_client::persistence::DEFAULT_UI_FONT_SIZE)),
            list,
            stride: 1,
            card_focus: cx.focus_handle(),
            first_focus: cx.focus_handle(),
            focus: cx.focus_handle().tab_stop(true),
            cancel_focus: cx.focus_handle(),
            confirm_focus: cx.focus_handle(),
            sheet_cancel: cx.focus_handle(),
            sheet_confirm: cx.focus_handle(),
            scrollbar: ScrollbarState::new(),
            child_list: ListState::new(0, ListAlignment::Top, px(96.)),
            child_scrollbar: ScrollbarState::new(),
            child_page: None,
            child_request: Uuid::nil(),
            child_error: None,
            preview: Default::default(),
            thumbnails: Default::default(),
            quick_look: false,
            refocus: false,
            sidebar: true,
            sidebar_scroll: ScrollHandle::new(),
            sidebar_scrollbar: ScrollbarState::new(),
            ancestors_scroll: ScrollHandle::new(),
            ancestors_scrollbar: ScrollbarState::new(),
            sheet: None,
            busy: false,
            appending: false,
            writing: false,
            request: Uuid::nil(),
            error: None,
            copy: None,
            replace: None,
        });
        if mode != HostPickerMode::SaveAs {
            self.load_host_page(Load::Visit(workspace), cx);
        }
        cx.notify();
    }

    pub(super) fn save_host_copy(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.visible_right_panel_file_path() else {
            return;
        };
        let Some(editor) = self.right_panel_file_editors.get(&path) else {
            return;
        };
        if editor.reading || !editor.writable(&self.server, self.selected_workspace_path()) {
            return;
        }
        let Some(root) = editor.workspace.clone() else {
            return;
        };
        let content = editor.state.read(cx).content().to_owned();
        self.pick_host_path(HostPickerMode::SaveAs, Some(root.clone()), cx, |_, _, _| {});
        if let Some(picker) = &mut self.host_picker {
            let (folder, _) = source_parts(&root, &path);
            picker.copy = Some((path, content));
            if picker.enhanced {
                self.load_host_page(Load::Visit(Some(folder)), cx);
            } else {
                picker.folder = Some(root);
            }
        }
    }

    fn host_picker_current(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(picker) = self.host_picker.as_ref() else {
            return false;
        };
        if picker.session != self.server.state.selected_session
            || picker.owner_root.as_deref() != self.selected_workspace_path()
            || !self.server.accepts(&picker.source)
        {
            self.host_picker = None;
            self.show_warning_toast(tr!("file_picker.daemon_disconnected"));
            cx.notify();
            return false;
        }
        true
    }

    fn confirm_host_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.host_picker_current(cx) {
            return;
        }
        let picker = self.host_picker.as_ref().unwrap();
        if picker.writing {
            return;
        }
        if picker.quick_look && picker.save() {
            self.toggle_picker_look(window, cx);
            return;
        }
        if let Some(sheet) = picker.sheet {
            match sheet {
                Sheet::Go if !picker.busy => {
                    let Some(fields) = &picker.fields else { return };
                    let raw = fields.prompt.read(cx).content();
                    if needs_navigation(picker.folder.as_deref(), raw, picker.error.is_some()) {
                        let path = (!raw.is_empty()).then(|| PathBuf::from(raw));
                        self.load_host_page(Load::Visit(path), cx);
                    } else {
                        self.dismiss_picker_sheet(window, cx);
                    }
                }
                Sheet::NewFolder | Sheet::Replace => self.write_picker_target(window, cx),
                _ => {}
            }
            return;
        }
        if !picker.can_confirm(cx) {
            return;
        }
        if picker.save() {
            self.write_picker_target(window, cx);
            return;
        }
        if picker.mode == HostPickerMode::File
            && let Some(item) = picker.selected_item()
            && item.entry.is_dir
        {
            self.load_host_page(Load::Visit(Some(item.entry.absolute_path.clone())), cx);
            return;
        }
        let mut picker = self.host_picker.take().unwrap();
        picker.restore_focus(window, cx);
        if picker.selection.indices.is_empty() {
            if let Some(folder) = picker.folder {
                (picker.accept)(self, folder, true, cx);
            }
        } else {
            for index in picker.selection.indices {
                let entry = &picker.rows[index].entry;
                (picker.accept)(self, entry.absolute_path.clone(), entry.is_dir, cx);
            }
        }
        cx.notify();
    }

    fn write_picker_target(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picker) = &mut self.host_picker else {
            return;
        };
        let Some(fields) = &picker.fields else { return };
        let creating = picker.sheet == Some(Sheet::NewFolder);
        let mut target = PathBuf::new();
        let operation = if creating {
            let Some(parent) = picker.folder.clone() else {
                return;
            };
            let name = fields.prompt.read(cx).content();
            if name.is_empty() {
                return;
            }
            WorkspaceOperation::CreatePickerFolder {
                parent,
                name: name.to_owned(),
                scope: picker.scope(),
            }
        } else {
            let Some((source, content)) = &picker.copy else {
                return;
            };
            let Some(root) = picker.scope() else { return };
            let raw = fields.name.read(cx).content();
            let Some(path) = copy_target(
                picker.location.relative.as_deref(),
                &picker.location.separator,
                raw,
                source,
                picker.legacy_save(),
            ) else {
                picker.error = Some(tr!("files.copy_path"));
                cx.notify();
                return;
            };
            target = path;
            let expected_version =
                confirmed_version(picker.sheet, picker.replace.as_ref(), &target);
            if picker.enhanced {
                WorkspaceOperation::SavePickerCopy {
                    root,
                    relative_path: target.clone(),
                    source: source.into(),
                    content: content.clone(),
                    expected_version,
                }
            } else {
                WorkspaceOperation::SaveAs {
                    root,
                    relative_path: target.clone(),
                    content: content.clone(),
                    expected_version,
                }
            }
        };
        picker.writing = true;
        picker.error = None;
        picker.request = Uuid::new_v4();
        picker.busy = false;
        picker.appending = false;
        let request = picker.request;
        for input in [&fields.name, &fields.prompt] {
            input.update(cx, |input, _| input.set_read_only(true));
        }
        let client = WorkspaceClient::new(picker.source.client.clone());
        self.editor_activity.changed();
        let write = self.editor_activity.begin_write();
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let _write = write;
            let result = cx
                .background_executor()
                .spawn(async move { client.request(operation) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this
                    .host_picker
                    .as_ref()
                    .is_none_or(|p| p.request != request)
                    || !this.host_picker_current(cx)
                {
                    return;
                }
                let picker = this.host_picker.as_mut().unwrap();
                picker.writing = false;
                if let Some(fields) = &picker.fields {
                    for input in [&fields.name, &fields.prompt] {
                        input.update(cx, |input, _| input.set_read_only(false));
                    }
                }
                if picker.sheet == Some(Sheet::Replace) {
                    picker.sheet = None;
                    picker.replace = None;
                    window.focus(&picker.focus, cx);
                }
                match result {
                    Ok(WorkspaceResult::PickerFolder { path }) if creating => {
                        this.dismiss_picker_sheet(window, cx);
                        this.load_host_page(Load::Visit(Some(path)), cx);
                    }
                    Ok(WorkspaceResult::TextFileWritten { .. }) if !creating => {
                        picker.restore_focus(window, cx);
                        this.host_picker = None;
                        this.show_toast(tr!("files.copy_saved"));
                        this.refresh_workspace_surfaces(cx);
                    }
                    Ok(WorkspaceResult::FileExists { version }) if !creating => {
                        picker.quick_look = false;
                        this.show_picker_sheet(Sheet::Replace, window, cx);
                        if let Some(picker) = &mut this.host_picker
                            && picker.sheet == Some(Sheet::Replace)
                        {
                            picker.replace = Some((target, version));
                        }
                    }
                    Err(error) => picker.error = Some(error.to_string()),
                    _ => picker.error = Some(tr!("file_picker.unsupported")),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

// Interpret only the separators recognized by the host. A Unix backslash
// is a valid filename character even when the viewer runs on Windows.
fn source_parts<'a>(root: &Path, source: &'a str) -> (PathBuf, &'a str) {
    let raw = root.to_string_lossy();
    let Some(parent) = md::host::parent(&raw, source) else {
        return (root.to_owned(), source);
    };
    let parent = parent.to_string_lossy();
    let sep = if raw.starts_with('/') && !raw.starts_with("//") {
        "/"
    } else {
        "\\"
    };
    let name = &source[parent.len() + 1..];
    let join = if raw.ends_with(sep) { "" } else { sep };
    (format!("{raw}{join}{parent}").into(), name)
}

fn copy_target(
    relative: Option<&Path>,
    separator: &str,
    name: &str,
    source: &str,
    legacy: bool,
) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let target = if legacy {
        name.to_owned()
    } else {
        let dir = relative?.to_str()?;
        if name.contains('/')
            || (separator == "\\" && name.contains('\\'))
            || matches!(name, "." | "..")
        {
            return None;
        }
        if dir.is_empty() {
            name.to_owned()
        } else {
            format!("{dir}{separator}{name}")
        }
    };
    (target != source).then(|| target.into())
}

// A version from a failed creation attempt is not permission to overwrite.
// Only the confirmation sheet for that exact spelling can authorize it.
fn confirmed_version(
    sheet: Option<Sheet>,
    pending: Option<&(PathBuf, String)>,
    target: &Path,
) -> Option<String> {
    let (path, version) = pending?;
    (sheet == Some(Sheet::Replace) && path.as_os_str() == target.as_os_str())
        .then(|| version.clone())
}

// Only the daemon can normalize the spelling of a host path. Path equality
// on the viewing device would fold separators and dot components locally.
fn needs_navigation(folder: Option<&Path>, typed: &str, failed: bool) -> bool {
    failed || folder.and_then(Path::to_str) != Some(typed)
}

/// Wrap at the dialog edges before GPUI can focus a control behind it.
fn cycle_picker_focus(
    card: &FocusHandle,
    first: &FocusHandle,
    last: &FocusHandle,
    reverse: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let (edge, target) = if reverse {
        (first, last)
    } else {
        (last, first)
    };
    if edge.is_focused(window) {
        window.focus(target, cx);
        return;
    }
    if reverse {
        window.focus_prev(cx);
    } else {
        window.focus_next(cx);
    }
    // A request may have disabled a previously focused footer button.
    if !card.contains_focused(window, cx) {
        window.focus(target, cx);
    }
}
