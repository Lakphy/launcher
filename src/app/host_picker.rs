//! The host owns paths, roots, enumeration order and validation. The client
//! only keeps one live picker, with a cancellable view of a paged listing.
use super::*;
use launcher_client::workspace::WorkingTreeEntry as HostEntry;
use launcher_client::{DaemonClient, WorkspaceClient, WorkspaceOperation, WorkspaceResult};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum HostPickerMode {
    Directory,
    Attachment,
    File,
    SaveAs,
}

const ROW_HEIGHT: f32 = 30.;

type Accept = Box<dyn FnOnce(&mut Launcher, PathBuf, &mut Context<Launcher>)>;
struct Fields {
    path: Entity<TextInput>,
    filter: Entity<TextInput>,
}

pub(super) struct HostPicker {
    mode: HostPickerMode,
    client: DaemonClient,
    session: Option<Uuid>,
    workspace: Option<PathBuf>,
    owner_root: Option<PathBuf>,
    accept: Option<Accept>,
    fields: Option<Fields>,
    folder: Option<PathBuf>,
    parent: Option<PathBuf>,
    root: Option<PathBuf>,
    query: String,
    hidden: bool,
    rows: Rc<Vec<HostEntry>>,
    cursor: Option<String>,
    row: usize,
    list: ListState,
    card_focus: FocusHandle,
    focus: FocusHandle,
    scrollbar: Rc<ScrollbarState>,
    busy: bool,
    request: Uuid,
    error: Option<String>,
    copy: Option<(String, String)>,
    replace: Option<(PathBuf, String)>,
}

// Only the daemon can normalize the spelling of a host path. Path equality
// on the viewing device would fold separators and dot components locally.
fn needs_navigation(folder: Option<&Path>, typed: &str, failed: bool) -> bool {
    failed || folder.and_then(Path::to_str) != Some(typed)
}

impl Launcher {
    pub(super) fn pick_host_path(
        &mut self,
        mode: HostPickerMode,
        workspace: Option<PathBuf>,
        cx: &mut Context<Self>,
        callback: impl FnOnce(&mut Self, PathBuf, &mut Context<Self>) + 'static,
    ) {
        let client = self.daemon.client();
        if !client
            .daemon_info()
            .capabilities
            .iter()
            .any(|c| c == "hostWorkspace")
        {
            self.show_warning_toast(tr!("file_picker.unsupported"));
            cx.notify();
            return;
        }
        self.host_picker = Some(HostPicker {
            mode,
            client,
            session: self.state.selected_session,
            workspace: workspace.clone(),
            owner_root: self.selected_workspace_path().map(Path::to_owned),
            folder: workspace,
            accept: Some(Box::new(callback)),
            parent: None,
            root: None,
            query: String::new(),
            hidden: false,
            fields: None,
            rows: Rc::default(),
            cursor: None,
            row: 0,
            list: ListState::new(0, ListAlignment::Top, px(128.)),
            card_focus: cx.focus_handle(),
            focus: cx.focus_handle(),
            scrollbar: ScrollbarState::new(),
            busy: false,
            request: Uuid::nil(),
            error: None,
            copy: None,
            replace: None,
        });
        if mode != HostPickerMode::SaveAs {
            self.load_host_page(false, cx);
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
        if editor.version.is_none()
            || editor.reading
            || !editor.belongs_to(&self.daemon.client())
            || editor.workspace.as_deref() != self.selected_workspace_path()
        {
            return;
        }
        let root = editor.workspace.clone();
        let content = editor.state.read(cx).content().to_owned();
        self.pick_host_path(HostPickerMode::SaveAs, root, cx, |_, _, _| {});
        if let Some(picker) = &mut self.host_picker {
            picker.copy = Some((path, content));
        }
    }

    fn host_picker_current(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(picker) = self.host_picker.as_ref() else {
            return false;
        };
        if picker.session != self.state.selected_session
            || picker.owner_root.as_deref() != self.selected_workspace_path()
            || !picker.client.same_connection(&self.daemon.client())
            || picker.client.is_disconnected()
        {
            self.host_picker = None;
            self.show_warning_toast(tr!("file_picker.daemon_disconnected"));
            cx.notify();
            return false;
        }
        true
    }

    fn load_host_page(&mut self, more: bool, cx: &mut Context<Self>) {
        if !self.host_picker_current(cx) {
            return;
        }
        let picker = self.host_picker.as_mut().unwrap();
        if more && (picker.busy || picker.cursor.is_none()) {
            return;
        }
        if !more {
            picker.rows = Rc::default();
            picker.list.reset(0);
            picker.cursor = None;
            picker.row = 0;
        }
        let operation = WorkspaceOperation::BrowseDirectoryPage {
            path: picker.folder.clone(),
            query: picker.query.clone(),
            hidden: picker.hidden,
            directories_only: picker.mode == HostPickerMode::Directory,
            cursor: picker.cursor.take(),
            limit: 200,
        };
        picker.busy = true;
        picker.error = None;
        let request = Uuid::new_v4();
        picker.request = request;
        let typed = picker
            .fields
            .as_ref()
            .map(|fields| fields.path.read(cx).content().to_owned())
            .or_else(|| {
                picker
                    .folder
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
            })
            .unwrap_or_default();
        let client = WorkspaceClient::new(picker.client.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { client.request(operation) })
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
                match result {
                    Ok(WorkspaceResult::DirectoryPage {
                        path,
                        parent,
                        filesystem_root,
                        entries,
                        next_cursor,
                        ..
                    }) => {
                        if !more
                            && let Some(fields) = &picker.fields
                            && fields.path.read(cx).content() == typed
                        {
                            fields.path.update(cx, |input, cx| {
                                input.set_content(path.to_string_lossy().into_owned(), cx)
                            });
                        }
                        picker.folder = Some(path);
                        picker.parent = parent;
                        picker.root = Some(filesystem_root);
                        picker.cursor = next_cursor;
                        let old = picker.rows.len();
                        if more {
                            picker.list.splice(old..old, entries.len());
                        } else {
                            // Splicing into the already painted empty list shifts
                            // its anchor past the new rows, hiding the selection.
                            picker
                                .list
                                .reset_with_uniform_height(entries.len(), px(ROW_HEIGHT));
                        }
                        Rc::make_mut(&mut picker.rows).extend(entries);
                    }
                    Err(error) => picker.error = Some(error.to_string()),
                    _ => picker.error = Some(tr!("file_picker.unsupported")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn visit_host_folder(&mut self, path: Option<PathBuf>, cx: &mut Context<Self>) {
        let Some(picker) = &mut self.host_picker else {
            return;
        };
        picker.folder = path;
        picker.query.clear();
        if let Some(fields) = &picker.fields {
            fields.filter.update(cx, |input, cx| input.clear(cx));
        }
        self.load_host_page(false, cx);
    }

    fn activate_host_row(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(picker) = &self.host_picker else {
            return;
        };
        let Some(entry) = picker.rows.get(index) else {
            return;
        };
        let path = entry.absolute_path.clone();
        if entry.is_dir {
            self.visit_host_folder(Some(path), cx);
        } else {
            self.accept_host_path(path, cx);
        }
    }

    fn accept_host_path(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if !self.host_picker_current(cx) {
            return;
        }
        if let Some(mut picker) = self.host_picker.take()
            && let Some(callback) = picker.accept.take()
        {
            callback(self, path, cx);
        }
        cx.notify();
    }

    fn confirm_host_picker(&mut self, cx: &mut Context<Self>) {
        if !self.host_picker_current(cx) {
            return;
        }
        let picker = self.host_picker.as_mut().unwrap();
        if picker.busy {
            return;
        }
        let Some(fields) = &picker.fields else { return };
        let raw = fields.path.read(cx).content();
        if picker.mode != HostPickerMode::SaveAs {
            if needs_navigation(picker.folder.as_deref(), raw, picker.error.is_some()) {
                let path = (!raw.trim().is_empty()).then(|| PathBuf::from(raw));
                self.visit_host_folder(path, cx);
            } else if picker.mode == HostPickerMode::File {
                let row = picker.row;
                self.activate_host_row(row, cx);
            } else if let Some(root) = picker.folder.clone() {
                self.accept_host_path(root, cx);
            }
            return;
        }
        let typed = PathBuf::from(raw);
        let Some(root) = picker.folder.clone() else {
            return;
        };
        let Some((source, _)) = &picker.copy else {
            return;
        };
        if typed.as_os_str().is_empty()
            || typed == Path::new(source)
            || self.selected_workspace_path() != Some(root.as_path())
        {
            if let Some(picker) = &mut self.host_picker {
                picker.error = Some(tr!("files.copy_path"));
            }
            cx.notify();
            return;
        }
        let picker = self.host_picker.as_mut().unwrap();
        if let Some(fields) = &picker.fields {
            fields.path.update(cx, |input, _| input.set_read_only(true));
        }
        let expected_version = picker
            .replace
            .take()
            .filter(|(p, _)| p == &typed)
            .map(|(_, version)| version);
        let operation = WorkspaceOperation::SaveAs {
            root,
            relative_path: typed.clone(),
            content: picker.copy.as_ref().unwrap().1.clone(),
            expected_version,
        };
        picker.busy = true;
        picker.error = None;
        let request = Uuid::new_v4();
        picker.request = request;
        let client = WorkspaceClient::new(picker.client.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { client.request(operation) })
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
                if let Some(fields) = &picker.fields {
                    fields
                        .path
                        .update(cx, |input, _| input.set_read_only(false));
                }
                match result {
                    Ok(WorkspaceResult::TextFileWritten { .. }) => {
                        this.host_picker = None;
                        this.show_toast(tr!("files.copy_saved"));
                        this.refresh_workspace_surfaces(cx);
                    }
                    Ok(WorkspaceResult::FileExists { version }) => {
                        picker.replace = Some((typed, version))
                    }
                    Err(error) => picker.error = Some(error.to_string()),
                    _ => picker.error = Some(tr!("file_picker.unsupported")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn host_picker_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picker) = &mut self.host_picker else {
            return;
        };
        if picker.fields.is_some() {
            return;
        }
        let path = cx.new(|cx| {
            TextInput::new(window, cx)
                .tab_stop()
                .placeholder(tr!("file_picker.path"))
                .select_all_on_focus_click()
        });
        let initial = picker
            .copy
            .as_ref()
            .map(|(source, _)| source.clone())
            .or_else(|| {
                picker
                    .folder
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
            })
            .unwrap_or_default();
        path.update(cx, |input, cx| input.set_content(initial, cx));
        let filter = cx.new(|cx| {
            TextInput::new(window, cx)
                .tab_stop()
                .placeholder(tr!("file_picker.filter_folder"))
        });
        let focus = if picker.mode == HostPickerMode::SaveAs {
            path.read(cx).focus()
        } else {
            filter.read(cx).focus()
        };
        picker.fields = Some(Fields {
            path: path.clone(),
            filter: filter.clone(),
        });
        cx.subscribe(&path, |this, input, event: &InputEvent, cx| {
            let Some(picker) = &mut this.host_picker else {
                return;
            };
            if picker.fields.as_ref().is_none_or(|f| f.path != input) {
                return;
            }
            match event {
                InputEvent::Submit(raw) if picker.mode != HostPickerMode::SaveAs => {
                    this.visit_host_folder(
                        (!raw.trim().is_empty()).then(|| PathBuf::from(raw.as_str())),
                        cx,
                    );
                }
                InputEvent::Submit(_) if picker.replace.is_none() => this.confirm_host_picker(cx),
                InputEvent::Edited => {
                    picker.replace = None;
                    cx.notify();
                }
                _ => {}
            }
        })
        .detach();
        cx.subscribe(&filter, |this, input, event: &InputEvent, cx| {
            let Some(picker) = &mut this.host_picker else {
                return;
            };
            if picker.fields.as_ref().is_none_or(|f| f.filter != input) {
                return;
            }
            let query = input.read(cx).content().to_owned();
            match event {
                InputEvent::Edited if query != picker.query => {
                    picker.query = query;
                    this.load_host_page(false, cx);
                }
                InputEvent::Submit(_) => {
                    let row = picker.row;
                    this.activate_host_row(row, cx);
                }
                _ => {}
            }
        })
        .detach();
        let card = picker.card_focus.clone();
        let owner = cx.entity().downgrade();
        window.on_next_frame(move |window, _| {
            window.on_next_frame(move |window, cx| {
                if owner.upgrade().is_some_and(|this| {
                    this.read(cx)
                        .host_picker
                        .as_ref()
                        .is_some_and(|picker| picker.card_focus == card)
                }) && !card.contains_focused(window, cx)
                {
                    window.focus(&focus, cx)
                }
            })
        });
    }

    pub(super) fn focus_host_picker_path(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(fields) = self
            .host_picker
            .as_ref()
            .and_then(|picker| picker.fields.as_ref())
        {
            window.focus(&fields.path.read(cx).focus(), cx);
            fields
                .path
                .update(cx, |input, cx| input.select_all_text(cx));
            cx.notify();
        }
    }

    pub(super) fn cancel_host_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .host_picker
            .as_ref()
            .is_none_or(|picker| picker.mode == HostPickerMode::SaveAs && picker.busy)
        {
            return;
        }
        self.host_picker = None;
        window.focus(&self.composer_focus(cx), cx);
        cx.notify();
    }

    fn host_picker_keys(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(picker) = &mut self.host_picker else {
            return;
        };
        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;
        if key == "tab" && !mods.platform && !mods.control && !mods.alt {
            // GPUI traverses the window. Keep focus inside the modal at either end.
            if mods.shift {
                window.focus_prev(cx);
            } else {
                window.focus_next(cx);
            }
            if !picker.card_focus.contains_focused(window, cx)
                && let Some(fields) = &picker.fields
            {
                window.focus(&fields.path.read(cx).focus(), cx);
            }
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if key == "l" && (mods.platform || mods.control) && !mods.alt && !mods.shift {
            self.focus_host_picker_path(window, cx);
            cx.stop_propagation();
            return;
        }
        if key == "escape" {
            self.cancel_host_picker(window, cx);
            cx.stop_propagation();
            return;
        } else if picker.mode != HostPickerMode::SaveAs && !event.keystroke.modifiers.modified() {
            let list_focused = picker.focus.is_focused(window);
            let filter_focused = picker
                .fields
                .as_ref()
                .is_some_and(|f| f.filter.read(cx).focus().is_focused(window));
            if !list_focused && !filter_focused {
                return;
            }
            let end = picker.rows.len().saturating_sub(1);
            match key {
                "down" => picker.row = (picker.row + 1).min(end),
                "up" => picker.row = picker.row.saturating_sub(1),
                "home" if list_focused => picker.row = 0,
                "end" if list_focused => picker.row = end,
                "enter" | "space" if list_focused => {
                    let row = picker.row;
                    self.activate_host_row(row, cx);
                    cx.stop_propagation();
                    return;
                }
                _ => return,
            }
            if !picker.rows.is_empty() {
                picker.list.scroll_to_reveal_item(picker.row)
            }
        } else {
            return;
        }
        cx.notify();
        cx.stop_propagation();
    }

    pub(super) fn render_host_picker(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        self.host_picker_fields(window, cx);
        let picker = self.host_picker.as_ref()?;
        let fields = picker.fields.as_ref()?;
        let theme = Theme::current(cx);
        let save = picker.mode == HostPickerMode::SaveAs;
        let disabled = picker.busy;
        let navigate = !save
            && needs_navigation(
                picker.folder.as_deref(),
                fields.path.read(cx).content(),
                picker.error.is_some(),
            );
        let title = match picker.mode {
            HostPickerMode::File => tr!("file_picker.show_files"),
            HostPickerMode::Directory => tr!("file_picker.choose_project_folder"),
            HostPickerMode::Attachment => tr!("file_picker.attach_from_daemon"),
            HostPickerMode::SaveAs => tr!("files.copy_path"),
        };
        let accept = match picker.mode {
            _ if navigate => tr!("file_picker.go"),
            HostPickerMode::SaveAs if picker.replace.is_some() => tr!("files.replace"),
            HostPickerMode::SaveAs => tr!("common.save"),
            HostPickerMode::Attachment => tr!("file_picker.attach"),
            _ => tr!("file_picker.open"),
        };
        let mut card = div()
            .id("host-picker-card")
            .track_focus(&picker.card_focus)
            .tab_group()
            .tab_stop(false)
            .capture_key_down(cx.listener(Self::host_picker_keys))
            .w_full()
            .max_w(px(640.))
            .max_h_full()
            .p(px(16.))
            .gap(px(10.))
            .rounded(tokens::radius::lg())
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.raised)
            .flex()
            .flex_col()
            .overflow_hidden()
            .text_color(theme.text)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
            .child(TextField::new("host-picker-path", fields.path.clone()).w_full());
        if !save {
            let mut actions = div().flex().gap(px(6.)).items_center();
            for (id, label, path) in [
                ("home", tr!("file_picker.home"), None),
                (
                    "parent",
                    tr!("file_picker.enclosing_folder"),
                    picker.parent.clone(),
                ),
                ("root", tr!("file_picker.file_system"), picker.root.clone()),
                (
                    "workspace",
                    tr!("files.workspace_files"),
                    picker.workspace.clone(),
                ),
            ] {
                if id != "home" && path.is_none() {
                    continue;
                }
                actions = actions.child(
                    button(id, ButtonVariant::Secondary, ButtonSize::Sm, false, &theme)
                        .child(label)
                        .on_activation(cx, move |this, _, cx| {
                            this.visit_host_folder(path.clone(), cx)
                        }),
                );
            }
            let rows = picker.rows.clone();
            let row = picker.row;
            let request = picker.request;
            let weak = cx.entity().downgrade();
            let list_state = picker.list.clone();
            let row_theme = theme;
            let body = list(list_state.clone(), move |ix, _, _| {
                let Some(entry) = rows.get(ix) else {
                    return div().into_any_element();
                };
                let weak = weak.clone();
                div()
                    .id(("host-entry", ix))
                    .h(px(ROW_HEIGHT))
                    .px(px(8.))
                    .w_full()
                    .rounded(tokens::radius::sm())
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .when(ix == row, |item| item.bg(row_theme.overlay_strong))
                    .hover(|item| item.bg(row_theme.overlay))
                    .child(icon(
                        if entry.is_dir {
                            "icons/folder.svg"
                        } else {
                            "icons/file.svg"
                        },
                        tokens::size::ICON_SM,
                        row_theme.text_secondary,
                    ))
                    .child(div().truncate().child(entry.name.clone()))
                    .when(ix == row, |item| {
                        item.child(icon(
                            "icons/chevron-right.svg",
                            tokens::size::ICON_XS,
                            row_theme.text,
                        ))
                    })
                    .on_click(move |_, _, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            if this
                                .host_picker
                                .as_ref()
                                .is_some_and(|p| p.request == request)
                            {
                                this.activate_host_row(ix, cx);
                            }
                        });
                    })
                    .into_any_element()
            })
            .size_full();
            card = card
                .child(actions)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div().flex_1().child(
                                TextField::new("host-picker-search", fields.filter.clone())
                                    .icon("icons/search.svg", tokens::size::ICON_MD)
                                    .w_full(),
                            ),
                        )
                        .child(
                            button(
                                "host-picker-hidden",
                                ButtonVariant::Ghost,
                                ButtonSize::Sm,
                                false,
                                &theme,
                            )
                            .when(picker.hidden, |item| {
                                item.child(icon(
                                    "icons/check.svg",
                                    tokens::size::ICON_XS,
                                    theme.text,
                                ))
                            })
                            .child(tr!("file_picker.hidden"))
                            .on_activation(cx, |this, _, cx| {
                                if let Some(p) = &mut this.host_picker {
                                    p.hidden = !p.hidden
                                }
                                this.load_host_page(false, cx);
                            }),
                        ),
                )
                .child(
                    div()
                        .id("host-picker-list")
                        .track_focus(&picker.focus)
                        .tab_index(0)
                        .tab_stop(true)
                        .h(px(300.))
                        .min_h_0()
                        .relative()
                        .rounded(tokens::radius::md())
                        .bg(theme.surface)
                        .overflow_hidden()
                        .border_1()
                        .border_color(theme.border)
                        .focus_visible(|style| style.border_color(theme.accent))
                        .child(body)
                        .child(scrollbar::vertical(&list_state, &picker.scrollbar)),
                )
                // Keep every input and button in place as the listing arrives.
                .child(
                    div()
                        .line_height(tokens::font::body_line())
                        .min_h(tokens::font::body_line())
                        .when(
                            picker.busy || (picker.rows.is_empty() && picker.error.is_none()),
                            |status| {
                                status.child(if picker.busy {
                                    tr!("file_picker.loading_folder")
                                } else {
                                    tr!("file_picker.no_matching_items")
                                })
                            },
                        ),
                );
        }
        if let Some((path, _)) = &picker.replace {
            card = card.child(div().text_color(theme.warning).child(tr!(
                "files.confirm_replace",
                path = path.display().to_string()
            )));
        } else if let Some(error) = &picker.error {
            card = card.child(div().text_color(theme.danger).child(error.clone()));
        }
        let footer = div()
            .flex()
            .items_center()
            .gap(px(8.))
            .when(!save, |footer| {
                footer.child(
                    button(
                        "host-picker-refresh",
                        ButtonVariant::Ghost,
                        ButtonSize::Sm,
                        false,
                        &theme,
                    )
                    .child(tr!("file_picker.refresh"))
                    .on_activation(cx, |this, _, cx| this.load_host_page(false, cx)),
                )
            })
            .when(picker.cursor.is_some(), |footer| {
                footer.child(
                    button(
                        "host-picker-more",
                        ButtonVariant::Secondary,
                        ButtonSize::Sm,
                        false,
                        &theme,
                    )
                    .child(tr!("file_picker.more"))
                    .on_activation(cx, |this, _, cx| this.load_host_page(true, cx)),
                )
            })
            .child(div().flex_1())
            .child(
                button(
                    "host-picker-cancel",
                    ButtonVariant::Secondary,
                    ButtonSize::Md,
                    save && picker.busy,
                    &theme,
                )
                .child(tr!("common.cancel"))
                .on_activation(cx, Self::cancel_host_picker),
            )
            .child(
                button(
                    "host-picker-confirm",
                    ButtonVariant::Primary,
                    ButtonSize::Md,
                    disabled,
                    &theme,
                )
                .child(accept)
                .when(!disabled, |button| {
                    button.on_activation(cx, |this, _, cx| this.confirm_host_picker(cx))
                }),
            );
        let layer = div()
            .id("host-picker")
            .absolute()
            .inset_0()
            .occlude()
            .bg(tokens::scrim::modal(&theme))
            .p(px(24.))
            .flex()
            .items_center()
            .justify_center()
            .child(card.child(footer));
        Some(gpui::deferred(layer).with_priority(6).into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_exact_host_reply_can_be_accepted_without_navigating() {
        let folder = Some(Path::new("parent/child"));
        assert!(!needs_navigation(folder, "parent/child", false));
        for typed in [
            "",
            "parent/child/",
            "parent/./child",
            "parent//child",
            r"parent\child",
        ] {
            assert!(needs_navigation(folder, typed, false));
        }
        assert!(needs_navigation(folder, "parent/child", true));
        assert!(needs_navigation(None, "", false));
    }
}
