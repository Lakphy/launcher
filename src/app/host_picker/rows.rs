//! The four presentations share a selection and a paged model. A frame
//! constructs only visible list rows, grid bands or one gallery strip.
use super::*;
use gpui_component::Disableable as _;

#[derive(Clone, Copy)]
struct Columns {
    scale: f32,
    modified: bool,
    created: bool,
    size: bool,
    kind: bool,
}

impl Columns {
    fn for_width(width: f32, enhanced: bool, scale: f32) -> Self {
        let width = width / scale;
        Self {
            scale,
            modified: enhanced && width >= 355.,
            created: enhanced && width >= 740.,
            size: enhanced && width >= 446.,
            kind: width >= if enhanced { 550. } else { 330. },
        }
    }
    fn fields(self) -> impl Iterator<Item = (PickerSort, f32)> {
        [
            (self.modified, PickerSort::Modified, 144.),
            (self.created, PickerSort::Created, 144.),
            (self.size, PickerSort::Size, 85.),
            (self.kind, PickerSort::Kind, 128.),
        ]
        .into_iter()
        .filter(|(show, _, _)| *show)
        .map(move |(_, key, width)| (key, width * self.scale))
    }
}

fn title(field: PickerSort) -> String {
    match field {
        PickerSort::Name => tr!("file_picker.name"),
        PickerSort::Modified => tr!("file_picker.modified"),
        PickerSort::Created => tr!("file_picker.created"),
        PickerSort::Kind => tr!("file_picker.kind"),
        PickerSort::Size => tr!("file_picker.size"),
    }
}

fn cell(item: &Item, field: PickerSort) -> &str {
    match field {
        PickerSort::Name => &item.entry.name,
        PickerSort::Modified => &item.modified,
        PickerSort::Created => &item.created,
        PickerSort::Kind => &item.kind,
        PickerSort::Size => &item.size,
    }
}

impl HostPicker {
    fn headers(&self, columns: Columns, theme: Theme, cx: &mut Context<Launcher>) -> Div {
        let mut header = div()
            .flex_none()
            .flex()
            .items_center()
            .h(px(self.row_height() + 2.))
            .px(tokens::space::sm())
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.surface);
        for (field, width) in std::iter::once((PickerSort::Name, 0.)).chain(columns.fields()) {
            let active = self.enhanced && self.prefs.sort == field;
            let label = title(field);
            let content = div()
                .flex()
                .items_center()
                .w_full()
                .gap(tokens::space::xs())
                .text_size(tokens::font::subhead())
                .line_height(tokens::font::subhead_line())
                .when(field == PickerSort::Size, |e| e.justify_end())
                .text_color(if active {
                    theme.text
                } else {
                    theme.text_secondary
                })
                .font_weight(if active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .child(div().min_w_0().truncate().child(label.clone()))
                .when(active, |e| {
                    e.child(icon(
                        if self.prefs.descending {
                            "icons/chevron-down.svg"
                        } else {
                            "icons/chevron-up.svg"
                        },
                        tokens::size::ICON_XS,
                        theme.text,
                    ))
                });
            let slot = div()
                .min_w_0()
                .when(width == 0., |e| e.flex_1())
                .when(width > 0., |e| {
                    e.w(px(width))
                        .flex_none()
                        .border_l_1()
                        .border_color(theme.border)
                });
            header = header.child(if self.enhanced {
                let hint = if !active {
                    label
                } else if self.prefs.descending {
                    tr!("file_picker.descending", field = label)
                } else {
                    tr!("file_picker.ascending", field = label)
                };
                slot.child(
                    button(
                        ("picker-sort", field as usize),
                        ButtonVariant::Ghost,
                        ButtonSize::Sm,
                        false,
                        &theme,
                    )
                    .w_full()
                    .h(px(self.row_height()))
                    .px(tokens::space::sm())
                    .accessibility_label(hint.clone())
                    .tooltip(hint)
                    .child(content)
                    .on_activation(cx, move |this, _, cx| this.sort_picker(field, cx)),
                )
            } else {
                slot.px(tokens::space::sm()).child(content)
            });
        }
        header
    }

    fn row(
        &self,
        index: usize,
        child: bool,
        columns: Columns,
        theme: Theme,
        owner: &WeakEntity<Launcher>,
    ) -> AnyElement {
        let Some(item) = (if child {
            self.child_page
                .as_ref()
                .and_then(|page| page.entries.get(index))
        } else {
            self.rows.get(index)
        }) else {
            return div().into_any_element();
        };
        let entry = &item.entry;
        let selected = !child && self.selection.indices.contains(&index);
        let disabled = self.mode == HostPickerMode::Directory && !entry.is_dir;
        let request = if child {
            self.child_request
        } else {
            self.request
        };
        let owner = owner.clone();
        let name: SharedString = entry.name.clone().into();
        let mut description =
            String::with_capacity(item.kind.len() + item.size.len() + item.modified.len() + 4);
        description.push_str(&item.kind);
        if entry.size.is_some() {
            description.push_str(", ");
            description.push_str(&item.size);
        }
        if entry.modified.is_some() {
            description.push_str(", ");
            description.push_str(&item.modified);
        }
        if disabled {
            description.push_str(", ");
            description.push_str(&tr_cow!("file_picker.choose_project_folder"));
        }
        let count = if child {
            self.child_page
                .as_ref()
                .filter(|page| page.cursor.is_none())
                .map(|page| page.entries.len())
        } else {
            self.total
                .or(self.cursor.is_none().then_some(self.rows.len()))
        };
        let base = div()
            .id((
                if child {
                    "picker-child"
                } else {
                    "picker-entry"
                },
                index,
            ))
            .role(gpui::Role::ListBoxOption)
            .aria_label(name.clone())
            .aria_description(description)
            .aria_position_in_set(index + 1)
            .when_some(count, |row, count| row.aria_size_of_set(count))
            .aria_selected(selected)
            .when(!child && self.selection.lead == Some(index), |row| {
                row.aria_active_descendant()
            })
            .tooltip(Tooltip::text(name.clone()))
            .text_color(theme.text)
            .rounded(tokens::radius::sm())
            .when(selected, |row| row.bg(theme.overlay_strong))
            .when(!disabled && !selected, |row| {
                row.hover(|s| s.bg(theme.overlay))
            })
            .when(disabled, |e| {
                e.opacity(0.5).on_click(|_, _, cx| cx.stop_propagation())
            })
            .when(!disabled, |e| {
                e.cursor_pointer()
                    .active(|s| s.bg(theme.border_strong))
                    .on_click(move |ev, window, cx| {
                        let _ = owner.update(cx, |this, cx| {
                            let Some(picker) = &this.host_picker else {
                                return;
                            };
                            if child {
                                if picker.child_request == request {
                                    this.promote_picker_column(Some(index), window, cx);
                                }
                                return;
                            }
                            if picker.request != request
                                || picker.writing
                                || picker.busy && !picker.appending
                            {
                                return;
                            }
                            window.focus(&picker.focus, cx);
                            let mods = ev.modifiers();
                            let double = ev.click_count() == 2 && !mods.modified();
                            this.select_picker_row(
                                index,
                                mods.shift,
                                mods.platform || mods.control,
                                cx,
                            );
                            if double {
                                this.open_picker_selection(window, cx);
                            }
                        });
                        cx.stop_propagation();
                    })
            });
        let label = div()
            .flex()
            .items_center()
            .min_w_0()
            .gap(tokens::space::xs())
            .when(selected, |label| label.font_weight(FontWeight::MEDIUM))
            .child(div().min_w_0().truncate().child(name))
            .when(selected, |label| {
                label.child(icon("icons/check.svg", tokens::size::ICON_SM, theme.text))
            });
        if matches!(self.prefs.view, View::Icons | View::Gallery) {
            let gallery = self.prefs.view == View::Gallery;
            return div()
                .min_w_0()
                .w(if gallery {
                    gpui::relative(1.)
                } else {
                    gpui::relative(1. / self.stride as f32)
                })
                .h_full()
                .p(tokens::space::xs())
                .child(
                    base.size_full()
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(tokens::space::sm())
                        .px(tokens::space::xs())
                        .child(self.thumbnail_or_icon(
                            index,
                            item,
                            if gallery { 38. } else { 54. },
                            selected,
                            &theme,
                        ))
                        .child(
                            label
                                .max_w_full()
                                .text_size(tokens::font::subhead())
                                .line_height(tokens::font::subhead_line()),
                        ),
                )
                .into_any_element();
        }

        let mut line = base
            .flex()
            .items_center()
            .h(px(self.row_height()))
            .w_full()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(tokens::space::sm())
                    .px(tokens::space::sm())
                    .child(item.icon(tokens::size::ICON_LG, selected, &theme))
                    .child(label.flex_1()),
            );
        if self.prefs.view == View::Columns {
            if entry.is_dir {
                line = line.child(div().mr(tokens::space::sm()).child(icon(
                    "icons/chevron-right.svg",
                    tokens::size::ICON_XS,
                    theme.text_secondary,
                )));
            }
        } else {
            for (field, width) in columns.fields() {
                line = line.child(
                    div()
                        .flex_none()
                        .w(px(width))
                        .px(tokens::space::sm())
                        .text_size(tokens::font::subhead())
                        .line_height(tokens::font::subhead_line())
                        .text_color(theme.text_secondary)
                        .when(field == PickerSort::Size, |e| e.text_right())
                        .truncate()
                        .child(cell(item, field).to_owned()),
                );
            }
        }
        line.into_any_element()
    }

    fn listing(
        &self,
        child: bool,
        width: f32,
        theme: Theme,
        cx: &mut Context<Launcher>,
    ) -> AnyElement {
        let columns = Columns::for_width(width, self.enhanced, self.metrics.scale);
        let (state, bar) = if child {
            (&self.child_list, &self.child_scrollbar)
        } else {
            (&self.list, &self.scrollbar)
        };
        let owner = cx.weak_entity();
        let items = list(state.clone(), move |band, _, cx| {
            let Some(launcher) = owner.upgrade() else {
                return div().into_any_element();
            };
            let Some(picker) = &launcher.read(cx).host_picker else {
                return div().into_any_element();
            };
            let first = band * picker.stride;
            div()
                .flex()
                .px(tokens::space::sm())
                .w_full()
                .h(px(picker.row_height()))
                .children(
                    (first..first + picker.stride)
                        .map(|i| picker.row(i, child, columns, theme, &owner)),
                )
                .into_any_element()
        })
        .size_full();
        let (loading, empty) = if child {
            (
                self.child_page.is_none(),
                self.child_page
                    .as_ref()
                    .is_some_and(|page| page.entries.is_empty()),
            )
        } else {
            (
                self.busy && !self.appending,
                self.rows.is_empty() && self.error.is_none(),
            )
        };
        let mut pane = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_hidden();
        if self.prefs.view == View::List {
            pane = pane.child(self.headers(columns, theme, cx));
        }
        let mut body = div()
            .id(if child {
                "picker-child-area"
            } else {
                "picker-area"
            })
            .relative()
            .flex_1()
            .min_h_0()
            .py(tokens::space::xs())
            .when(!child, |area| {
                area.on_click(cx.listener(|this, ev: &gpui::ClickEvent, window, cx| {
                    if !ev.is_keyboard()
                        && let Some(picker) = &mut this.host_picker
                    {
                        window.focus(&picker.focus, cx);
                        picker.tail = None;
                        picker.selection = Selection::default();
                        this.picker_selection_changed(cx);
                    }
                }))
            });
        let failed = child && self.child_error.is_some();
        if loading || empty || failed {
            let (text, graphic) = if child && let Some(err) = &self.child_error {
                (
                    err.clone(),
                    icon("icons/alert.svg", tokens::size::ICON_LG, theme.danger).into_any_element(),
                )
            } else if loading {
                (
                    tr!("file_picker.loading_folder"),
                    spinner(tokens::size::ICON_LG, theme.text_secondary),
                )
            } else if !child && !self.query.is_empty() {
                (
                    tr!("file_picker.no_matching_items"),
                    icon(
                        "icons/search.svg",
                        tokens::size::ICON_LG,
                        theme.text_secondary,
                    )
                    .into_any_element(),
                )
            } else {
                (
                    tr!("file_picker.empty_folder"),
                    icon(
                        "icons/folder-open.svg",
                        tokens::size::ICON_LG,
                        theme.text_secondary,
                    )
                    .into_any_element(),
                )
            };
            body = body
                .role(if failed {
                    gpui::Role::Alert
                } else {
                    gpui::Role::Status
                })
                .aria_label(text.clone())
                .flex()
                .flex_col()
                .gap(tokens::space::sm())
                .p(tokens::space::lg())
                .items_center()
                .justify_center()
                .text_center()
                .text_color(theme.text_secondary)
                .text_size(tokens::font::subhead())
                .line_height(tokens::font::subhead_line())
                .child(graphic)
                .child(text);
        } else {
            body = body.child(items).child(scrollbar::vertical(state, bar));
        }
        pane = pane.child(body);
        if child && self.child_page.as_ref().is_some_and(|p| p.cursor.is_some()) {
            pane = pane.child(
                button(
                    "picker-enter-column",
                    ButtonVariant::Ghost,
                    ButtonSize::Md,
                    false,
                    &theme,
                )
                .label(tr!("file_picker.more"))
                .on_activation(cx, |this, window, cx| {
                    this.promote_picker_column(None, window, cx)
                }),
            );
        }
        pane.into_any_element()
    }

    fn details(&self, with_image: bool, theme: Theme) -> AnyElement {
        let frame = div()
            .relative()
            .flex_none()
            .h_full()
            .w(px(self.metrics.preview_width))
            .border_l_1()
            .border_color(theme.border)
            .overflow_hidden();
        let mut pane = div()
            .id("picker-info")
            .role(gpui::Role::Group)
            .flex()
            .flex_col()
            .size_full()
            .p(tokens::space::lg())
            .gap(tokens::space::md())
            .overflow_y_scroll()
            .track_scroll(&self.preview.details_scroll)
            .whitespace_normal()
            .text_size(tokens::font::subhead())
            .line_height(tokens::font::subhead_line());
        let Some(item) = self.selected_item() else {
            return frame
                .child(
                    pane.aria_label(tr_cow!("file_picker.no_selection"))
                        .items_center()
                        .justify_center()
                        .text_center()
                        .text_color(theme.text_secondary)
                        .child(tr!("file_picker.no_selection")),
                )
                .into_any_element();
        };
        if with_image {
            pane = pane.child(
                div()
                    .w_full()
                    .h(sp(142.))
                    .flex_none()
                    .child(self.preview.render(item, false, &theme)),
            );
        }
        pane = pane
            .aria_label(item.entry.name.clone())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_none()
                    .gap(tokens::space::xs())
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(tokens::font::headline())
                            .line_height(tokens::font::headline_line())
                            .child(item.entry.name.clone()),
                    )
                    .child(
                        div()
                            .text_color(theme.text_secondary)
                            .child(item.kind.clone()),
                    ),
            )
            .child(h_divider(theme.border).flex_none());
        let info = &self.preview.info;
        let path = item.entry.absolute_path.to_string_lossy().into_owned();
        for (label, value) in [
            (
                tr!("picker_info.host_kind"),
                info.kind.as_ref().filter(|kind| *kind != &item.kind),
            ),
            (
                title(PickerSort::Size),
                item.entry.size.as_ref().map(|_| &item.size_detail),
            ),
            (tr!("file_picker.on_disk"), info.on_disk.as_ref()),
            (
                title(PickerSort::Created),
                item.entry.created.as_ref().map(|_| &item.created),
            ),
            (
                title(PickerSort::Modified),
                item.entry.modified.as_ref().map(|_| &item.modified),
            ),
            (tr!("file_picker.last_opened"), info.last_opened.as_ref()),
            (tr!("file_picker.tags"), info.tags.as_ref()),
            (tr!("file_picker.path"), Some(&path)),
        ] {
            let Some(value) = value else { continue };
            pane = pane.child(
                div()
                    .flex()
                    .flex_col()
                    .flex_none()
                    .child(
                        div()
                            .text_size(tokens::font::caption())
                            .line_height(tokens::font::caption_line())
                            .text_color(theme.text_secondary)
                            .child(label),
                    )
                    .child(value.clone()),
            );
        }
        frame
            .child(pane)
            .child(scrollbar::vertical(
                &self.preview.details_scroll,
                &self.preview.details_bar,
            ))
            .into_any_element()
    }

    pub(super) fn gallery_range(&self, width: f32) -> Range<usize> {
        let width = if self.metrics.show_gallery_details(width) {
            width - self.metrics.preview_width
        } else {
            width
        };
        let controls = 2. * (tokens::size::TOOLBAR_BUTTON + tokens::space::SM);
        let slots = (((width - controls) / (self.metrics.tile_width - 14.)).floor() as usize)
            .max(1)
            .min(self.rows.len());
        let current = self.selection.lead.unwrap_or(0);
        let first = current
            .saturating_sub(slots / 2)
            .min(self.rows.len() - slots);
        first..first + slots
    }

    fn gallery(&self, width: f32, theme: Theme, cx: &mut Context<Launcher>) -> AnyElement {
        let current = self.selection.lead.unwrap_or(0);
        let owner = cx.weak_entity();
        let mut strip = div()
            .h(px(self.metrics.filmstrip_height))
            .on_scroll(cx.listener(|this, event: &gpui::ScrollEvent, _, cx| {
                let Some(picker) = &mut this.host_picker else {
                    return;
                };
                let delta = event.delta.pixel_delta(px(45.));
                let (x, y) = (f32::from(delta.x), f32::from(delta.y));
                picker.gallery_scroll += if x.abs() > y.abs() { x } else { y };
                if picker.gallery_scroll.abs() >= 42. {
                    let forward = picker.gallery_scroll < 0.;
                    picker.gallery_scroll = 0.;
                    this.move_picker_selection(if forward { "right" } else { "left" }, false, cx);
                }
                cx.stop_propagation();
            }))
            .flex_none()
            .flex()
            .items_center()
            .px(tokens::space::sm())
            .border_t_1()
            .border_color(theme.border);
        let arrow = |next: bool, cx: &mut Context<Launcher>| {
            let (id, asset, hint) = if next {
                (
                    "gallery-next",
                    "icons/arrow-right.svg",
                    tr!("file_picker.next"),
                )
            } else {
                (
                    "gallery-prev",
                    "icons/arrow-left.svg",
                    tr!("file_picker.previous"),
                )
            };
            toolbar_icon_button(id, asset, theme)
                .accessibility_label(hint.clone())
                .tooltip(hint)
                .disabled(if next {
                    current + 1 >= self.rows.len() && self.cursor.is_none()
                } else {
                    current == 0
                })
                .on_activation(cx, move |this, _, cx| {
                    this.move_picker_selection(if next { "right" } else { "left" }, false, cx)
                })
        };
        strip = strip
            .child(arrow(false, cx))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .children(self.gallery_range(width).map(|i| {
                        div()
                            .flex_1()
                            .min_w_0()
                            .max_w(px(self.metrics.tile_width))
                            .h_full()
                            .child(self.row(
                                i,
                                false,
                                Columns::for_width(0., false, self.metrics.scale),
                                theme,
                                &owner,
                            ))
                    })),
            )
            .child(arrow(true, cx));
        let mut stage = div().flex_1().min_h_0().p(tokens::space::lg());
        if let Some(item) = self.selected_item() {
            stage = stage.child(self.preview.render(item, true, &theme));
        } else {
            stage = stage
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme.text_secondary)
                .text_size(tokens::font::subhead())
                .line_height(tokens::font::subhead_line())
                .child(tr!("file_picker.no_selection"));
        }
        div()
            .flex()
            .flex_col()
            .min_w_0()
            .flex_1()
            .h_full()
            .child(stage)
            .child(strip)
            .into_any_element()
    }

    pub(super) fn browser(
        &self,
        width: f32,
        theme: Theme,
        cx: &mut Context<Launcher>,
    ) -> AnyElement {
        // Quick Look owns the same focus and preview scroll handles while it
        // covers the browser. Keep just the layout slot behind the dialog.
        if self.quick_look && self.selected_item().is_some() {
            return div().flex_1().min_h_0().into_any_element();
        }
        let view = self.prefs.view;
        let has_child =
            view == View::Columns && self.selected_item().is_some_and(|item| item.entry.is_dir);
        let mut body = div()
            .id("host-picker-list")
            .role(gpui::Role::ListBox)
            .aria_label(tr_cow!("file_picker.files"))
            .track_focus(&self.focus)
            .tab_index(0)
            .tab_stop(true)
            .flex()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .bg(theme.surface)
            .border_1()
            .border_color(theme.surface)
            .focus_visible(|s| s.border_color(theme.accent));
        if view == View::Gallery && !self.rows.is_empty() && (!self.busy || self.appending) {
            body = body.child(self.gallery(width, theme, cx));
            if self.metrics.show_gallery_details(width) {
                body = body.child(self.details(false, theme));
            }
        } else if view == View::Columns {
            body = body.child(self.listing(false, width, theme, cx));
            if has_child {
                body = body
                    .child(v_divider(theme.border).h_full().flex_none())
                    .child(self.listing(true, width, theme, cx));
            } else if width >= self.metrics.preview_width + 178. * self.metrics.scale {
                body = body.child(self.details(true, theme));
            }
        } else {
            let panel =
                view != View::Gallery && self.prefs.preview && self.metrics.show_preview(width);
            let list_width = if panel {
                width - self.metrics.preview_width
            } else {
                width
            };
            body = body.child(self.listing(false, list_width, theme, cx));
            if panel {
                body = body.child(self.details(true, theme));
            }
        }
        body.into_any_element()
    }

    pub(super) fn look_overlay(
        &self,
        width: f32,
        theme: Theme,
        cx: &mut Context<Launcher>,
    ) -> Option<AnyElement> {
        let item = self.selected_item()?;
        let has_details = self.metrics.show_gallery_details(width);
        Some(
            div()
                .id("picker-look")
                .role(gpui::Role::Dialog)
                .aria_label(item.entry.name.clone())
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .flex_col()
                .rounded(px(tokens::radius::concentric(tokens::radius::LG, 1.)))
                .bg(theme.raised)
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(tokens::space::sm())
                        .px(tokens::space::md())
                        .py(tokens::space::sm())
                        .child(
                            toolbar_icon_button("picker-end-look", "icons/x.svg", theme)
                                .track_focus(&self.sheet_cancel)
                                .accessibility_label(tr!("common.close"))
                                .tooltip(tr!("common.close"))
                                .on_activation(cx, Launcher::toggle_picker_look),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(item.entry.name.clone()),
                        ),
                )
                .child(h_divider(theme.border).flex_none())
                .child(
                    div()
                        .flex()
                        .flex_1()
                        .min_h_0()
                        .pb(tokens::space::md())
                        .child(
                            div()
                                .id("picker-look-content")
                                .role(gpui::Role::Group)
                                .aria_label(item.entry.name.clone())
                                .aria_description(item.kind.clone())
                                .track_focus(&self.focus)
                                .tab_index(0)
                                .tab_stop(true)
                                .on_key_down(cx.listener(
                                    move |this, event: &KeyDownEvent, _, cx| {
                                        if let Some(picker) = &this.host_picker
                                            && picker.preview.scroll_page(event, has_details)
                                        {
                                            cx.notify();
                                            cx.stop_propagation();
                                        }
                                    },
                                ))
                                .min_w_0()
                                .flex_1()
                                .h_full()
                                .border_1()
                                .border_color(theme.raised)
                                .focus_visible(|s| s.border_color(theme.accent))
                                .p(tokens::space::lg())
                                .child(self.preview.render(item, true, &theme)),
                        )
                        .when(has_details, |body| body.child(self.details(false, theme))),
                )
                .into_any_element(),
        )
    }
}
