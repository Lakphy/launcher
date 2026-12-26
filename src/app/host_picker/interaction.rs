use super::*;
use crate::ui::menu::focus_after_mount;
use gpui_component::input::{InputEvent as FilterEvent, InputState};

#[derive(Default)]
pub(super) struct TypeSelect {
    prefix: String,
    last: Option<Instant>,
}

impl TypeSelect {
    pub(super) fn push(&mut self, raw: &str, now: Instant) -> &str {
        if self
            .last
            .is_some_and(|last| now.saturating_duration_since(last) > Duration::from_millis(900))
        {
            self.prefix.clear();
        }
        self.last = Some(now);
        self.prefix.extend(raw.chars().flat_map(char::to_lowercase));
        &self.prefix
    }
}

impl Launcher {
    pub(super) fn host_picker_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picker) = &mut self.host_picker else {
            return;
        };
        if picker.fields.is_some() {
            if std::mem::take(&mut picker.refocus) {
                window.focus(&picker.focus, cx);
            }
            return;
        }
        let filter =
            cx.new(|cx| InputState::new(window, cx).placeholder(tr!("file_picker.filter_folder")));
        let name = cx.new(|cx| {
            TextInput::new(window, cx)
                .tab_stop()
                .placeholder(tr!("file_picker.name"))
        });
        let prompt = cx.new(|cx| {
            TextInput::new(window, cx)
                .tab_stop()
                .select_all_on_focus_click()
        });
        if let (Some((source, _)), Some(root)) = (&picker.copy, &picker.workspace) {
            let initial = if picker.legacy_save() {
                source.as_str()
            } else {
                source_parts(root, source).1
            };
            name.update(cx, |field, cx| {
                field.set_content(initial.to_owned(), cx);
                let end = initial
                    .rfind('.')
                    .filter(|n| *n > 0)
                    .unwrap_or(initial.len());
                field.select_range(0..end, cx);
            });
        }
        let focus = if picker.save() {
            name.read(cx).focus()
        } else {
            picker.focus.clone()
        };
        cx.subscribe_in(
            &filter,
            window,
            |this, input, event: &FilterEvent, window, cx| {
                let Some(picker) = &mut this.host_picker else {
                    return;
                };
                if picker.writing
                    || picker.sheet.is_some()
                    || picker.quick_look
                    || picker
                        .fields
                        .as_ref()
                        .is_none_or(|fields| &fields.filter != input)
                {
                    return;
                }
                match event {
                    FilterEvent::Change => {
                        // Preserve the host's locale and matching semantics.
                        let query = input.read(cx).value();
                        if query.as_ref() != picker.query {
                            picker.query = query.to_string();
                            this.load_host_page(Load::Search, cx);
                        }
                    }
                    FilterEvent::PressEnter { .. } if !picker.busy => {
                        if picker.selection.lead.is_none() {
                            this.move_picker_selection("home", false, cx);
                        }
                        this.open_picker_selection(window, cx);
                    }
                    _ => {}
                }
            },
        )
        .detach();
        for input in [&name, &prompt] {
            cx.subscribe_in(
                input,
                window,
                |this, input, event: &InputEvent, window, cx| {
                    let Some(picker) = &mut this.host_picker else {
                        return;
                    };
                    let Some(fields) = &picker.fields else { return };
                    if picker.writing {
                        return;
                    }
                    if (&fields.name == input && picker.sheet.is_none())
                        || (&fields.prompt == input
                            && matches!(picker.sheet, Some(Sheet::Go | Sheet::NewFolder)))
                    {
                        match event {
                            InputEvent::Submit(_) => this.confirm_host_picker(window, cx),
                            InputEvent::Edited => {
                                picker.replace = None;
                                picker.error = None;
                                if picker.sheet == Some(Sheet::Go) && picker.busy {
                                    picker.request = Uuid::new_v4();
                                    picker.busy = false;
                                }
                                cx.notify();
                            }
                            _ => {}
                        }
                    }
                },
            )
            .detach();
        }
        picker.fields = Some(Fields {
            filter,
            window: window.window_handle(),
            name,
            prompt,
            previous: window.focused(cx),
        });
        let card = picker.card_focus.clone();
        window.on_next_frame(move |window, _| {
            window.on_next_frame(move |window, cx| {
                if focus.is_rendered(window) && !card.contains_focused(window, cx) {
                    window.focus(&focus, cx);
                }
            })
        });
    }

    pub(super) fn show_picker_sheet(
        &mut self,
        sheet: Sheet,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(picker) = &mut self.host_picker else {
            return;
        };
        let Some(fields) = &picker.fields else { return };
        if picker.writing
            || picker.quick_look
            || picker.sheet.is_some()
            || picker.busy
            || (sheet == Sheet::NewFolder && (!picker.enhanced || picker.folder.is_none()))
        {
            return;
        }
        picker.sheet = Some(sheet);
        picker.ancestors_scroll.set_offset(Default::default());
        picker.error = None;
        let focus = if sheet == Sheet::Replace {
            picker.sheet_cancel.clone()
        } else {
            let initial = if sheet == Sheet::Go {
                picker
                    .folder
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default()
            } else {
                tr!("file_picker.untitled_folder")
            };
            fields.prompt.update(cx, |input, cx| {
                input.set_placeholder(
                    if sheet == Sheet::Go {
                        tr!("file_picker.path")
                    } else {
                        tr!("file_picker.name")
                    },
                    cx,
                );
                input.set_content(initial, cx);
                input.select_all_text(cx);
            });
            fields.prompt.read(cx).focus()
        };
        focus_after_mount(focus, window);
        cx.notify();
    }

    pub(super) fn dismiss_picker_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picker) = &mut self.host_picker else {
            return;
        };
        if picker.writing {
            return;
        }
        picker.sheet = None;
        picker.error = None;
        picker.replace = None;
        if picker.busy {
            picker.request = Uuid::new_v4();
            picker.busy = false;
        }
        let focus = if picker.save() {
            picker.fields.as_ref().unwrap().name.read(cx).focus()
        } else {
            picker.focus.clone()
        };
        window.focus(&focus, cx);
        cx.notify();
    }

    pub(in crate::app) fn focus_host_picker_path(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(picker) = &self.host_picker else {
            return;
        };
        if picker.legacy_save() {
            if let Some(fields) = &picker.fields {
                window.focus(&fields.name.read(cx).focus(), cx);
                fields
                    .name
                    .update(cx, |field, cx| field.select_all_text(cx));
            }
        } else {
            self.show_picker_sheet(Sheet::Go, window, cx);
        }
    }

    pub(in crate::app) fn cancel_host_picker(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(picker) = &mut self.host_picker else {
            return;
        };
        if picker.writing {
            return;
        }
        if picker.sheet.is_some() {
            self.dismiss_picker_sheet(window, cx);
        } else if picker.quick_look {
            self.toggle_picker_look(window, cx);
        } else {
            picker.restore_focus(window, cx);
            self.host_picker = None;
            cx.notify();
        }
    }

    pub(super) fn set_picker_view(&mut self, view: View, cx: &mut Context<Self>) {
        let Some(picker) = &mut self.host_picker else {
            return;
        };
        if picker.prefs.view == view || picker.writing {
            return;
        }
        picker.prefs.view = view;
        self.picker_preferences.view = view;
        picker.reset_list();
        self.picker_selection_changed(cx);
    }

    pub(super) fn sort_picker(&mut self, sort: PickerSort, cx: &mut Context<Self>) {
        let Some(picker) = &mut self.host_picker else {
            return;
        };
        if !picker.enhanced || picker.writing {
            return;
        }
        let descending = if picker.prefs.sort == sort {
            !picker.prefs.descending
        } else {
            matches!(
                sort,
                PickerSort::Size | PickerSort::Created | PickerSort::Modified
            )
        };
        picker.prefs.sort = sort;
        picker.prefs.descending = descending;
        self.picker_preferences = picker.prefs;
        self.load_host_page(Load::Refresh, cx);
    }

    pub(super) fn toggle_picker_hidden(&mut self, cx: &mut Context<Self>) {
        let Some(picker) = &mut self.host_picker else {
            return;
        };
        if picker.writing || picker.legacy_save() {
            return;
        }
        picker.prefs.hidden = !picker.prefs.hidden;
        self.picker_preferences.hidden = picker.prefs.hidden;
        self.load_host_page(Load::Refresh, cx);
    }

    pub(super) fn toggle_picker_preview(&mut self, cx: &mut Context<Self>) {
        let Some(picker) = &mut self.host_picker else {
            return;
        };
        picker.prefs.preview = !picker.prefs.preview;
        self.picker_preferences.preview = picker.prefs.preview;
        self.update_picker_preview(cx);
        cx.notify();
    }

    pub(super) fn toggle_picker_look(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picker) = &mut self.host_picker else {
            return;
        };
        if picker.selected_item().is_none() || picker.writing {
            return;
        }
        let was_previewing = picker.preview_item().is_some();
        picker.quick_look = !picker.quick_look;
        window.focus(&picker.focus, cx);
        if was_previewing != picker.preview_item().is_some()
            || (picker.prefs.view == View::Columns
                && picker.selected_item().is_some_and(|item| item.entry.is_dir))
        {
            self.update_picker_preview(cx);
        }
        cx.notify();
    }

    pub(super) fn select_picker_row(
        &mut self,
        index: usize,
        extend: bool,
        toggle: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(picker) = &mut self.host_picker else {
            return;
        };
        if picker.writing || (picker.busy && !picker.appending) || picker.sheet.is_some() {
            return;
        }
        let Some(item) = picker.rows.get(index) else {
            return;
        };
        if picker.mode == HostPickerMode::Directory && !item.entry.is_dir {
            return;
        }
        let multi = picker.mode == HostPickerMode::Attachment;
        picker.tail = None;
        picker
            .selection
            .select(index, multi && extend, multi && toggle);
        picker.replace = None;
        if picker.save()
            && !item.entry.is_dir
            && let Some(fields) = &picker.fields
        {
            fields.name.update(cx, |input, cx| {
                input.set_content(item.entry.name.clone(), cx)
            });
        }
        picker.list.scroll_to_reveal_item(index / picker.stride);
        if picker.selection.lead.is_none() {
            picker.quick_look = false;
        }
        let more = index + 12 >= picker.rows.len() && picker.cursor.is_some();
        self.picker_selection_changed(cx);
        if more {
            self.load_host_page(Load::More, cx);
        }
    }

    pub(super) fn open_picker_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picker) = &self.host_picker else {
            return;
        };
        if picker.writing
            || picker.quick_look
            || picker.sheet.is_some()
            || picker.busy && !picker.appending
            || picker.selection.lead.is_none()
        {
            return;
        }
        if let Some(item) = picker.selected_item()
            && item.entry.is_dir
            && picker.selection.indices.len() == 1
        {
            if picker.child_page.is_some() {
                self.promote_picker_column(None, window, cx);
            } else {
                self.load_host_page(Load::Visit(Some(item.entry.absolute_path.clone())), cx);
            }
        } else if !picker.save() {
            self.confirm_host_picker(window, cx);
        } else if let Some(fields) = &picker.fields {
            window.focus(&fields.name.read(cx).focus(), cx);
        }
    }

    pub(super) fn move_picker_selection(
        &mut self,
        key: &str,
        extend: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(picker) = &self.host_picker else {
            return;
        };
        let len = picker.rows.len();
        if len == 0 {
            return;
        }
        let step = match key {
            "up" | "down" => picker.stride,
            "pageup" | "pagedown" => picker.stride * if picker.stride == 1 { 12 } else { 3 },
            _ => 1,
        };
        let backwards = matches!(key, "left" | "up" | "pageup" | "end");
        let start = match key {
            "home" => 0,
            "end" => len - 1,
            _ => match picker.selection.lead {
                None => {
                    if backwards {
                        len - 1
                    } else {
                        0
                    }
                }
                Some(i) if backwards => i.saturating_sub(step),
                Some(i) => (i + step).min(len - 1),
            },
        };
        let enabled =
            |i: &usize| picker.mode != HostPickerMode::Directory || picker.rows[*i].entry.is_dir;
        let index = if backwards {
            (0..=start).rev().find(enabled)
        } else {
            (start..len).find(enabled)
        };
        if let Some(index) = index {
            self.select_picker_row(index, extend, false, cx);
        } else if !backwards {
            self.load_host_page(Load::More, cx);
        }
    }

    pub(super) fn picker_parent(&mut self, cx: &mut Context<Self>) {
        if let Some(path) = self
            .host_picker
            .as_ref()
            .and_then(|p| p.location.parent.clone())
        {
            self.load_host_page(Load::Visit(Some(path)), cx);
        }
    }

    pub(super) fn host_picker_keys(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(picker) = &mut self.host_picker else {
            return;
        };
        let Some(fields) = &picker.fields else { return };
        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;
        let command = mods.platform || mods.control;
        if key == "tab" && !command && !mods.alt {
            if picker.writing {
                cx.stop_propagation();
                return;
            }
            let (first, last) = if let Some(sheet) = picker.sheet {
                let first = if sheet == Sheet::Replace {
                    picker.sheet_cancel.clone()
                } else {
                    fields.prompt.read(cx).focus()
                };
                let last = if picker.busy {
                    picker.sheet_cancel.clone()
                } else {
                    picker.sheet_confirm.clone()
                };
                (first, last)
            } else if picker.quick_look {
                // The drawer overlays the browser. Never walk the obscured
                // toolbar and footer between the two visible targets.
                let target = if picker.focus.is_focused(window) {
                    &picker.sheet_cancel
                } else {
                    &picker.focus
                };
                window.focus(target, cx);
                cx.stop_propagation();
                return;
            } else {
                let first = if picker.save() {
                    fields.name.read(cx).focus()
                } else {
                    picker.first_focus.clone()
                };
                (
                    first,
                    if picker.can_confirm(cx) {
                        picker.confirm_focus.clone()
                    } else {
                        picker.cancel_focus.clone()
                    },
                )
            };
            cycle_picker_focus(&picker.card_focus, &first, &last, mods.shift, window, cx);
        } else if key == "escape" {
            self.cancel_host_picker(window, cx);
        } else if picker.sheet.is_some() || picker.writing || picker.legacy_save() {
            return;
        } else if picker.quick_look {
            match key {
                "space" => self.toggle_picker_look(window, cx),
                "up" | "left" => self.move_picker_selection("left", false, cx),
                "down" | "right" => self.move_picker_selection("right", false, cx),
                "enter" if picker.focus.is_focused(window) => self.confirm_host_picker(window, cx),
                _ => return,
            }
        } else if command && !mods.alt {
            match (key, mods.shift) {
                ("n", true) => self.show_picker_sheet(Sheet::NewFolder, window, cx),
                ("." | ">", true) => self.toggle_picker_hidden(cx),
                ("up", false) => self.picker_parent(cx),
                ("down", false) => self.open_picker_selection(window, cx),
                ("r", false) => self.load_host_page(Load::Refresh, cx),
                ("1", false) => self.set_picker_view(View::Icons, cx),
                ("2", false) => self.set_picker_view(View::List, cx),
                ("3", false) => self.set_picker_view(View::Columns, cx),
                ("4", false) => self.set_picker_view(View::Gallery, cx),
                ("h", true) => {
                    let home = picker.location.home.clone();
                    self.load_host_page(Load::Visit(home), cx);
                }
                ("d", true) | ("o", true) | ("a", true) => {
                    let id = match key {
                        "d" => "desktop",
                        "a" => "applications",
                        _ => "documents",
                    };
                    if let Some(path) = picker
                        .location
                        .places
                        .iter()
                        .find(|p| p.key == id)
                        .map(|p| p.path.clone())
                    {
                        self.load_host_page(Load::Visit(Some(path)), cx);
                    }
                }
                ("a", false)
                    if picker.mode == HostPickerMode::Attachment
                        && picker.focus.is_focused(window) =>
                {
                    self.picker_tail_action(TailAction::SelectAll, cx);
                }
                _ => return,
            }
        } else if !mods.alt && picker.focus.is_focused(window) {
            match key {
                "space" => self.toggle_picker_look(window, cx),
                "enter" => self.confirm_host_picker(window, cx),
                "left" if !matches!(picker.prefs.view, View::Icons | View::Gallery) => {
                    self.picker_parent(cx)
                }
                "right" if !matches!(picker.prefs.view, View::Icons | View::Gallery) => {
                    if picker.selection.indices.len() == 1
                        && picker.selected_item().is_some_and(|item| item.entry.is_dir)
                    {
                        self.open_picker_selection(window, cx);
                    }
                }
                "end" => self.picker_tail_action(TailAction::End { extend: mods.shift }, cx),
                "up" | "down" | "home" | "left" | "right" | "pageup" | "pagedown" => {
                    self.move_picker_selection(key, mods.shift, cx)
                }
                "/" | "~" => {
                    self.show_picker_sheet(Sheet::Go, window, cx);
                    if let Some(fields) = self.host_picker.as_ref().and_then(|p| p.fields.as_ref())
                    {
                        fields
                            .prompt
                            .update(cx, |field, cx| field.set_content(key.to_owned(), cx));
                    }
                }
                _ if key.chars().count() == 1 => {
                    let raw = event.keystroke.key_char.as_deref().unwrap_or(key);
                    let prefix = picker.type_select.push(raw, Instant::now());
                    let prefix_len = prefix.chars().count();
                    let index = picker.rows.iter().position(|item| {
                        (picker.mode != HostPickerMode::Directory || item.entry.is_dir)
                            && item
                                .entry
                                .name
                                .chars()
                                .flat_map(char::to_lowercase)
                                .take(prefix_len)
                                .eq(prefix.chars())
                    });
                    if let Some(index) = index {
                        self.select_picker_row(index, false, false, cx);
                    }
                }
                _ => return,
            }
        } else {
            return;
        }
        cx.stop_propagation();
        cx.notify();
    }
}
