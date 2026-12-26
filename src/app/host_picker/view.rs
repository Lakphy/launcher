use super::*;
use crate::ui::text_field::filter_input;
use gpui_component::{
    Disableable as _, Icon, Sizable as _,
    alert::Alert,
    button::Button,
    input,
    tab::{Tab, TabBar},
};
use tokens::{font, radius, size, space};

/// Use the same geometry for virtual rows, scrolling and thumbnail requests.
/// Keep the normal hit targets at smaller text sizes and grow for larger text.
#[derive(Clone, Copy, PartialEq)]
pub(super) struct Metrics {
    pub scale: f32,
    pub row_height: f32,
    pub tile_width: f32,
    pub tile_height: f32,
    pub filmstrip_height: f32,
    pub preview_width: f32,
}

impl Metrics {
    pub(super) fn new(rem: Pixels) -> Self {
        let scale = (f32::from(rem) / launcher_client::persistence::DEFAULT_UI_FONT_SIZE).max(1.);
        let label = f32::from(font::subhead_line().to_pixels(rem)).ceil();
        Self {
            scale,
            row_height: size::ROW_COMPACT
                .max(f32::from(font::body_line().to_pixels(rem)).ceil() + space::SM),
            tile_width: (106. + (scale - 1.) * 72.).ceil(),
            tile_height: 104_f32.max((54. * scale).ceil() + label + space::XXL),
            filmstrip_height: 92_f32.max((38. * scale).ceil() + label + space::XXL),
            preview_width: (222. + (scale - 1.) * 100.).ceil(),
        }
    }

    pub(super) fn show_preview(self, width: f32) -> bool {
        width >= self.preview_width + 258. * self.scale
    }

    pub(super) fn show_gallery_details(self, width: f32) -> bool {
        width >= self.preview_width + 268. * self.scale
    }

    pub(super) fn stride(self, width: f32, prefs: Preferences) -> usize {
        if prefs.view != View::Icons {
            return 1;
        }
        let preview = if prefs.preview && self.show_preview(width) {
            self.preview_width
        } else {
            0.
        };
        ((width - preview - 14.) / self.tile_width).floor().max(1.) as usize
    }

    fn sidebar_width(self) -> f32 {
        (184. + 72. * (self.scale - 1.)).ceil()
    }
}

fn tool(id: &'static str, asset: &'static str, label: String, theme: Theme) -> Button {
    toolbar_icon_button(id, asset, theme)
        .accessibility_label(label.clone())
        .tooltip(label)
}

fn leaf(path: &Path, separator: &str) -> String {
    let raw = path.to_string_lossy();
    let name = if separator == "\\" {
        raw.rsplit(['/', '\\']).next()
    } else {
        raw.rsplit('/').next()
    };
    name.filter(|name| !name.is_empty())
        .unwrap_or(&raw)
        .to_owned()
}

fn place(key: &str) -> Option<(String, &'static str)> {
    Some(match key {
        "desktop" => (tr!("file_picker.desktop"), "icons/monitor.svg"),
        "documents" => (tr!("file_picker.documents"), "icons/file-text.svg"),
        "downloads" => (tr!("file_picker.downloads"), "icons/download.svg"),
        "applications" => (tr!("file_picker.applications"), "icons/layout-grid.svg"),
        "pictures" => (tr!("file_picker.pictures"), "icons/image.svg"),
        "movies" => (tr!("file_picker.movies"), "icons/film.svg"),
        "music" => (tr!("file_picker.music"), "icons/music.svg"),
        _ => return None,
    })
}

impl View {
    /// The order matches the standard Command-1 through Command-4 shortcuts.
    const ALL: [Self; 4] = [Self::Icons, Self::List, Self::Columns, Self::Gallery];

    fn tab(self) -> Tab {
        let (path, label) = match self {
            Self::Icons => ("icons/layout-grid.svg", tr!("file_picker.icons")),
            Self::List => ("icons/list.svg", tr!("file_picker.list")),
            Self::Columns => ("icons/columns-3.svg", tr!("file_picker.columns")),
            Self::Gallery => (
                "icons/gallery-horizontal-end.svg",
                tr!("file_picker.gallery"),
            ),
        };
        Tab::new()
            .icon(Icon::default().path(path))
            .aria_label(label.clone())
            .tooltip(Tooltip::text(label))
    }

    pub(super) fn control<E: 'static>(
        self,
        cx: &mut Context<E>,
        select: impl Fn(&mut E, Self, &mut Context<E>) + 'static,
    ) -> TabBar {
        segmented::control(
            "picker-views",
            Self::ALL.iter().position(|view| *view == self).unwrap(),
            false,
            Self::ALL.map(Self::tab),
            cx,
            move |this, index, _, cx| select(this, Self::ALL[index], cx),
        )
        .flex_none()
    }
}

impl HostPicker {
    fn title(&self) -> String {
        match self.mode {
            HostPickerMode::Directory => tr!("file_picker.open_project"),
            HostPickerMode::File => tr!("file_picker.show_files"),
            HostPickerMode::SaveAs => tr!("file_picker.save_as"),
            HostPickerMode::Attachment => tr!("file_picker.attach_from_daemon"),
        }
    }

    fn folder_name(&self, path: &Path) -> String {
        if let Some(item) = self
            .location
            .places
            .iter()
            .find(|place| place.path.as_os_str() == path.as_os_str())
            && let Some((name, _)) = place(&item.key)
        {
            return name;
        }
        leaf(path, &self.location.separator)
    }

    fn toolbar(&self, width: f32, theme: Theme, cx: &mut Context<Launcher>) -> Div {
        let fields = self.fields.as_ref().unwrap();
        let nav = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(space::xs())
            .child(
                tool(
                    "picker-sidebar",
                    "icons/panel-left.svg",
                    tr!("file_picker.sidebar"),
                    theme,
                )
                .track_focus(&self.first_focus)
                .toggled(self.sidebar)
                .when(self.sidebar, |e| e.bg(theme.overlay_strong))
                .on_activation(cx, |this, _, cx| {
                    if let Some(picker) = &mut this.host_picker {
                        picker.sidebar = !picker.sidebar;
                        cx.notify();
                    }
                }),
            )
            .child(
                tool(
                    "picker-back",
                    "icons/arrow-left.svg",
                    tr!("file_picker.back"),
                    theme,
                )
                .disabled(self.history.back.is_empty())
                .on_activation(cx, |this, _, cx| this.picker_history(false, cx)),
            )
            .child(
                tool(
                    "picker-forward",
                    "icons/arrow-right.svg",
                    tr!("file_picker.forward"),
                    theme,
                )
                .disabled(self.history.forward.is_empty())
                .on_activation(cx, |this, _, cx| this.picker_history(true, cx)),
            )
            .child(
                tool(
                    "picker-up",
                    "icons/arrow-up.svg",
                    tr!("file_picker.enclosing_folder"),
                    theme,
                )
                .disabled(self.location.parent.is_none())
                .on_activation(cx, |this, _, cx| this.picker_parent(cx)),
            );
        let switch = self.prefs.view.control(cx, Launcher::set_picker_view);
        let compact = width < 640. + 260. * (self.metrics.scale - 1.);
        let folder = self
            .folder
            .as_ref()
            .map(|path| self.folder_name(path))
            .unwrap_or_else(|| self.title());
        let location = button(
            "picker-location",
            ButtonVariant::Secondary,
            ButtonSize::Md,
            self.busy,
            &theme,
        )
        .w_full()
        .max_w(px(290.))
        .px(space::sm())
        .accessibility_label(tr!("file_picker.go_to_folder"))
        .tooltip(
            self.folder
                .as_ref()
                .map(|f| f.to_string_lossy().into_owned())
                .unwrap_or_else(|| tr!("file_picker.path")),
        )
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap(space::xs())
                .child(icon(
                    "icons/folder.svg",
                    size::ICON_MD,
                    theme.text_secondary,
                ))
                .child(div().flex_1().min_w_0().truncate().child(folder))
                .child(icon(
                    "icons/chevrons-up-down.svg",
                    size::ICON_SM,
                    theme.text_secondary,
                )),
        )
        .on_activation(cx, Launcher::focus_host_picker_path);
        let search = filter_input(
            "picker-search",
            &fields.filter,
            tr!("file_picker.filter_folder"),
        )
        .prefix(icon("icons/search.svg", size::ICON_SM, theme.text_tertiary))
        .cleanable(true)
        .tab_index(0)
        .disabled(self.writing)
        .w_full();
        let mut bar = div()
            .flex()
            .flex_col()
            .flex_none()
            .gap(space::xs())
            .px(space::md())
            .py(space::md());
        let line = || div().flex().items_center().gap(space::sm());
        let location = div()
            .flex_1()
            .flex()
            .justify_center()
            .min_w_0()
            .child(location);
        if compact {
            bar = bar.child(line().child(nav).child(location)).child(
                line()
                    .child(switch)
                    .child(div().flex_1().min_w_0().child(search)),
            );
        } else {
            bar = bar.child(
                line()
                    .child(nav)
                    .child(switch)
                    .child(location)
                    .child(div().w(px((width * 0.23).clamp(156., 264.))).child(search)),
            );
        }
        bar
    }

    fn sidebar(&self, theme: Theme, cx: &mut Context<Launcher>) -> AnyElement {
        let mut panel = sidebar_ui::nav_list();
        let section = |label: String| {
            div()
                .flex_none()
                .px(px(sidebar_ui::NAV_ITEM_PADDING_X))
                .mt(space::md())
                .mb(space::xs())
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(font::subhead())
                .line_height(font::subhead_line())
                .text_color(theme.text_tertiary)
                .child(label)
        };
        let mut next = 0usize;
        let mut destination = |label: String, asset: &'static str, path: &Path| {
            let active = self
                .folder
                .as_ref()
                .is_some_and(|p| p.as_os_str() == path.as_os_str());
            let path = path.to_owned();
            next += 1;
            sidebar_ui::nav_item(("picker-place", next), asset, label, active, &theme)
                .min_h(px(self.metrics.row_height))
                .tooltip(Tooltip::text(path.to_string_lossy().into_owned()))
                .on_activation(cx, move |this, _, cx| {
                    this.load_host_page(Load::Visit(Some(path.clone())), cx)
                })
        };
        panel = panel.child(section(tr!("file_picker.favorites")));
        if let Some(path) = self.workspace.as_ref().or(self.owner_root.as_ref()) {
            panel = panel.child(destination(
                tr!("file_picker.workspace"),
                "icons/folder-open.svg",
                path,
            ));
        }
        if !self.save() {
            if let Some(home) = &self.location.home {
                panel = panel.child(destination(self.folder_name(home), "icons/house.svg", home));
            } else {
                panel = panel.child(destination(
                    tr!("file_picker.home"),
                    "icons/house.svg",
                    Path::new("~"),
                ));
            }
            for item in &self.location.places {
                if let Some((label, asset)) = place(&item.key) {
                    panel = panel.child(destination(label, asset, &item.path));
                }
            }
            if let Some(root) = &self.location.root {
                panel = panel
                    .child(section(tr!("file_picker.locations")))
                    .child(destination(
                        tr!("file_picker.file_system"),
                        "icons/hard-drive.svg",
                        root,
                    ));
                for item in &self.location.places {
                    if item.key == "volume" && root.as_os_str() != item.path.as_os_str() {
                        panel = panel.child(destination(
                            self.folder_name(&item.path),
                            "icons/hard-drive.svg",
                            &item.path,
                        ));
                    }
                }
            }
        }
        let mut recent = HashSet::new();
        for path in self.history.back.iter().rev() {
            if self
                .folder
                .as_ref()
                .is_some_and(|p| p.as_os_str() == path.as_os_str())
                || !recent.insert(path.as_os_str())
            {
                continue;
            }
            if recent.len() == 1 {
                panel = panel.child(section(tr!("file_picker.recent_folders")));
            }
            panel = panel.child(destination(
                self.folder_name(path),
                "icons/folder.svg",
                path,
            ));
            if recent.len() == 5 {
                break;
            }
        }
        let scroll = sidebar_ui::scroll_body(
            "picker-places",
            self.sidebar_scroll.offset().y < px(-0.5),
            div()
                .id("picker-places-viewport")
                .size_full()
                .overflow_y_scroll()
                .track_scroll(&self.sidebar_scroll)
                .px(px(sidebar_ui::PADDING_X))
                .pb(space::md())
                .child(panel),
            scrollbar::vertical(&self.sidebar_scroll, &self.sidebar_scrollbar),
            &theme,
        );
        // The window sidebar sits on native vibrancy. Use the inset surface
        // underneath the same shell inside an opaque dialog.
        div()
            .w(px(self.metrics.sidebar_width()))
            .h_full()
            .flex_none()
            .bg(theme.inset)
            .child(sidebar_ui::SidebarShell::new(self.metrics.sidebar_width()).body(scroll))
            .into_any_element()
    }

    fn path_bar(&self, width: f32, theme: Theme, cx: &mut Context<Launcher>) -> Div {
        let mut bar = div()
            .flex()
            .items_center()
            .flex_none()
            .px(space::sm())
            .h(size::titlebar_height());
        let count = self.location.ancestors.len();
        let slots = (((width - 156.) / 125.).floor() as usize).clamp(1, 6);
        if count > slots {
            bar = bar.child(
                tool(
                    "picker-ancestors",
                    "icons/ellipsis.svg",
                    tr!("file_picker.go_to_folder"),
                    theme,
                )
                .on_activation(cx, Launcher::focus_host_picker_path),
            );
        }
        for (i, path) in self
            .location
            .ancestors
            .iter()
            .enumerate()
            .skip(count.saturating_sub(slots))
        {
            let label = self.folder_name(path);
            let path = path.clone();
            if i != 0 {
                bar = bar.child(icon(
                    "icons/chevron-right.svg",
                    size::ICON_XS,
                    theme.text_tertiary,
                ));
            }
            bar = bar.child(
                button(
                    ("picker-crumb", i),
                    ButtonVariant::Ghost,
                    ButtonSize::Sm,
                    false,
                    &theme,
                )
                .min_w_0()
                .max_w(px(135.))
                .px(space::xs())
                .accessibility_label(label.clone())
                .tooltip(path.to_string_lossy().into_owned())
                .child(div().min_w_0().truncate().child(label))
                .on_activation(cx, move |this, _, cx| {
                    this.load_host_page(Load::Visit(Some(path.clone())), cx)
                }),
            );
        }
        bar = bar.child(div().flex_1());
        if self.cursor.is_some() {
            bar = bar.child(
                button(
                    "picker-more",
                    ButtonVariant::Ghost,
                    ButtonSize::Sm,
                    self.busy,
                    &theme,
                )
                .label(tr!("file_picker.more"))
                .on_activation(cx, |this, _, cx| this.load_host_page(Load::More, cx)),
            );
        }
        bar.child(
            tool(
                "picker-refresh",
                "icons/rotate-cw.svg",
                tr!("file_picker.refresh"),
                theme,
            )
            .on_activation(cx, |this, _, cx| this.load_host_page(Load::Refresh, cx)),
        )
    }

    fn footer(&self, width: f32, body_width: f32, theme: Theme, cx: &mut Context<Launcher>) -> Div {
        let mut row = div()
            .flex()
            .items_center()
            .flex_none()
            .py(space::md())
            .gap(space::sm())
            .px(space::lg());
        if !self.legacy_save() {
            if self.enhanced {
                let label = tr!("file_picker.new_folder");
                row = row.child(
                    button(
                        "picker-mkdir",
                        ButtonVariant::Secondary,
                        ButtonSize::Md,
                        self.writing || self.busy || self.folder.is_none(),
                        &theme,
                    )
                    .accessibility_label(label.clone())
                    .tooltip(label.clone())
                    .when(width > 580., |e| e.label(label))
                    .when(width <= 580., |e| {
                        e.child(icon("icons/folder-new.svg", size::ICON_MD, theme.text))
                    })
                    .on_activation(cx, |this, window, cx| {
                        this.show_picker_sheet(Sheet::NewFolder, window, cx)
                    }),
                );
            }
            row = row.child(
                tool(
                    "picker-hidden",
                    if self.prefs.hidden {
                        "icons/eye.svg"
                    } else {
                        "icons/eye-off.svg"
                    },
                    tr!("file_picker.hidden"),
                    theme,
                )
                .toggled(self.prefs.hidden)
                .when(self.prefs.hidden, |e| e.bg(theme.overlay_strong))
                .on_activation(cx, |this, _, cx| this.toggle_picker_hidden(cx)),
            );
            if !matches!(self.prefs.view, View::Columns | View::Gallery)
                && self.metrics.show_preview(body_width)
            {
                row = row.child(
                    tool(
                        "picker-preview",
                        "icons/panel-right.svg",
                        tr!("file_picker.preview"),
                        theme,
                    )
                    .toggled(self.prefs.preview)
                    .when(self.prefs.preview, |e| e.bg(theme.overlay_strong))
                    .on_activation(cx, |this, _, cx| this.toggle_picker_preview(cx)),
                );
            }
            let count = self.total.unwrap_or(self.rows.len());
            let status = if self.busy {
                tr!("file_picker.loading_folder")
            } else if self.selection.indices.len() > 1 {
                tr!(
                    "file_picker.selected_count",
                    count = self.selection.indices.len()
                )
            } else if let Some(item) = self.selected_item() {
                format!("{}  ·  {}", item.entry.name, item.kind)
            } else if count == 1 {
                tr!("file_picker.one_item")
            } else {
                tr!("file_picker.item_count", count = count)
            };
            row = row.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_center()
                    .text_size(font::subhead())
                    .line_height(font::subhead_line())
                    .text_color(theme.text_secondary)
                    .truncate()
                    .child(status),
            );
        } else {
            row = row.child(div().flex_1());
        }
        let confirm = match self.mode {
            HostPickerMode::Directory => tr!("file_picker.choose"),
            HostPickerMode::File => tr!("file_picker.open"),
            HostPickerMode::Attachment => tr!("file_picker.attach"),
            HostPickerMode::SaveAs => tr!("common.save"),
        };
        let enabled = self.can_confirm(cx);
        row.child(
            button(
                "host-picker-cancel",
                ButtonVariant::Secondary,
                ButtonSize::Md,
                self.writing,
                &theme,
            )
            .min_w(px(80.))
            .track_focus(&self.cancel_focus)
            .label(tr!("common.cancel"))
            .on_activation(cx, Launcher::cancel_host_picker),
        )
        .child(
            button(
                "host-picker-confirm",
                ButtonVariant::Primary,
                ButtonSize::Md,
                !enabled,
                &theme,
            )
            .min_w(px(80.))
            .track_focus(&self.confirm_focus)
            .label(confirm)
            .on_activation(cx, Launcher::confirm_host_picker),
        )
    }

    fn sheet_view(&self, theme: Theme, cx: &mut Context<Launcher>) -> Option<AnyElement> {
        let sheet = self.sheet?;
        let fields = self.fields.as_ref()?;
        let (title, confirm) = match sheet {
            Sheet::Go => (tr!("file_picker.go_to_folder"), tr!("file_picker.go")),
            Sheet::NewFolder => (tr!("file_picker.new_folder"), tr!("file_picker.create")),
            Sheet::Replace => (
                tr!(
                    "files.confirm_replace",
                    path = self.replace.as_ref()?.0.display().to_string()
                ),
                tr!("files.replace"),
            ),
        };
        let mut prompt = div()
            .id("picker-sheet")
            .role(gpui::Role::Dialog)
            .aria_label(title.clone())
            .w_full()
            .max_w(px(464.))
            .max_h_full()
            .overflow_hidden()
            .p(space::lg())
            .flex()
            .flex_col()
            .gap(space::md())
            .bg(theme.raised)
            .border_1()
            .border_color(theme.border_strong)
            .rounded(radius::lg())
            .child(
                div()
                    .text_size(font::headline())
                    .line_height(font::headline_line())
                    .font_weight(FontWeight::SEMIBOLD)
                    .whitespace_normal()
                    .child(title),
            );
        if sheet != Sheet::Replace {
            prompt = prompt.child(
                TextField::new("picker-prompt", fields.prompt.clone())
                    .w_full()
                    .invalid(self.error.is_some()),
            );
        }
        if sheet == Sheet::Go && !self.location.ancestors.is_empty() {
            let mut places = div()
                .id("picker-parent-list")
                .flex()
                .flex_col()
                .min_h_0()
                .max_h(px(7. * size::CONTROL_MD))
                .track_scroll(&self.ancestors_scroll)
                .overflow_y_scroll();
            for (index, path) in self.location.ancestors.iter().rev().enumerate() {
                let label = self.folder_name(path);
                let path = path.clone();
                places = places.child(
                    button(
                        ("picker-parent", index),
                        ButtonVariant::Ghost,
                        ButtonSize::Md,
                        self.busy,
                        &theme,
                    )
                    .accessibility_label(label.clone())
                    .tooltip(path.to_string_lossy().into_owned())
                    .w_full()
                    .flex_none()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(space::sm())
                            .w_full()
                            .child(icon(
                                "icons/folder.svg",
                                size::ICON_MD,
                                theme.text_secondary,
                            ))
                            .child(div().flex_1().min_w_0().truncate().child(label)),
                    )
                    .on_activation(cx, move |this, _, cx| {
                        this.load_host_page(Load::Visit(Some(path.clone())), cx)
                    }),
                );
            }
            prompt = prompt.child(div().min_h_0().relative().child(places).child(
                scrollbar::vertical(&self.ancestors_scroll, &self.ancestors_scrollbar),
            ));
        }
        if let Some(error) = &self.error {
            prompt = prompt.child(Alert::error("picker-sheet-error", error.clone()).small());
        }
        prompt = prompt.child(
            div()
                .flex()
                .items_center()
                .justify_end()
                .gap(space::sm())
                .flex_none()
                .child(
                    button(
                        "picker-dismiss-sheet",
                        ButtonVariant::Secondary,
                        ButtonSize::Md,
                        self.writing,
                        &theme,
                    )
                    .track_focus(&self.sheet_cancel)
                    .min_w(px(80.))
                    .label(tr!("common.cancel"))
                    .on_activation(cx, Launcher::dismiss_picker_sheet),
                )
                .child(
                    button(
                        "picker-accept-sheet",
                        if sheet == Sheet::Replace {
                            ButtonVariant::Destructive
                        } else {
                            ButtonVariant::Primary
                        },
                        ButtonSize::Md,
                        self.busy || self.writing,
                        &theme,
                    )
                    .track_focus(&self.sheet_confirm)
                    .min_w(px(80.))
                    .label(confirm)
                    .on_activation(cx, Launcher::confirm_host_picker),
                ),
        );
        Some(
            div()
                .absolute()
                .inset_0()
                .occlude()
                .rounded(px(radius::concentric(radius::LG, 1.)))
                .bg(tokens::scrim::modal(&theme))
                .flex()
                .items_center()
                .justify_center()
                .p(space::md())
                .child(prompt)
                .into_any_element(),
        )
    }
}

impl Launcher {
    pub(in crate::app) fn render_host_picker(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        self.host_picker_fields(window, cx);
        let picker = self.host_picker.as_mut()?;
        let theme = Theme::current(cx);
        let viewport = window.viewport_size();
        let metrics = Metrics::new(window.rem_size());
        let (max_width, max_height) = if picker.legacy_save() {
            (570., 300.)
        } else {
            (
                984. + 240. * (metrics.scale - 1.),
                610. + 168. * (metrics.scale - 1.),
            )
        };
        let width = (f32::from(viewport.width) - 2. * space::LG).clamp(300., max_width);
        let height = (f32::from(viewport.height) - 2. * space::LG).clamp(220., max_height);
        let sidebar = picker.sidebar && width >= 700.;
        // Deduct both card borders and the divider beside the sidebar.
        let body_width = width
            - 2.
            - if sidebar {
                metrics.sidebar_width() + 1.
            } else {
                0.
            };
        let stride = metrics.stride(body_width, picker.prefs);
        if picker.stride != stride || picker.metrics != metrics {
            picker.metrics = metrics;
            picker.stride = stride;
            picker.reset_list();
            if let Some(page) = &picker.child_page {
                picker
                    .child_list
                    .reset_with_uniform_height(page.entries.len(), px(metrics.row_height));
            }
        }
        picker.observe_thumbnails(body_width, height, cx);
        let fields = picker.fields.as_ref()?;
        let mut card =
            div()
                .id("host-picker-card")
                .role(gpui::Role::Dialog)
                .aria_label(picker.title())
                .track_focus(&picker.card_focus)
                .tab_group()
                .tab_stop(false)
                .capture_key_down(cx.listener(Self::host_picker_keys))
                .capture_action(cx.listener(|this, _: &input::MoveUp, window, cx| {
                    this.picker_search_arrow("up", window, cx)
                }))
                .capture_action(cx.listener(|this, _: &input::MoveDown, window, cx| {
                    this.picker_search_arrow("down", window, cx)
                }))
                .on_action(cx.listener(|this, _: &OpenFind, window, cx| {
                    if let Some(picker) = &this.host_picker
                        && picker.sheet.is_none()
                        && !picker.quick_look
                        && !picker.legacy_save()
                        && let Some(fields) = &picker.fields
                    {
                        fields.filter.update(cx, |input, cx| {
                            input.focus(window, cx);
                            input.select_all(window, cx);
                        });
                    }
                }))
                .on_action(cx.listener(|this, _: &FindPrevious, window, cx| {
                    this.focus_host_picker_path(window, cx)
                }))
                .on_action(cx.listener(|this, _: &CloseWindow, window, cx| {
                    this.cancel_host_picker(window, cx)
                }))
                .on_action(cx.listener(|this, _: &NewProject, window, cx| {
                    this.open_picker_selection(window, cx)
                }))
                .on_action(cx.listener(|this, _: &SaveFile, window, cx| {
                    if this
                        .host_picker
                        .as_ref()
                        .is_some_and(|p| p.save() && p.sheet.is_none() && !p.quick_look)
                    {
                        this.confirm_host_picker(window, cx);
                    }
                }))
                .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| {
                    if let Some(picker) = &mut this.host_picker {
                        picker.sidebar = !picker.sidebar;
                        cx.notify();
                    }
                }))
                .on_action(cx.listener(|this, _: &CopySelection, _, cx| {
                    if let Some(picker) = &this.host_picker
                        && !picker.selection.indices.is_empty()
                    {
                        let paths = picker
                            .selection
                            .indices
                            .iter()
                            .map(|i| picker.rows[*i].entry.absolute_path.to_string_lossy())
                            .collect::<Vec<_>>()
                            .join("\n");
                        cx.write_to_clipboard(ClipboardItem::new_string(paths));
                    }
                }))
                .on_action(|_: &NewSession, _, _| {})
                .on_action(|_: &SwitchTaskForward, _, _| {})
                .on_action(|_: &SwitchTaskBackward, _, _| {})
                .on_action(|_: &OpenSettings, _, _| {})
                .on_action(|_: &ToggleCommandPalette, _, _| {})
                .on_action(|_: &ToggleModelPicker, _, _| {})
                .on_action(|_: &ToggleUsagePanel, _, _| {})
                .on_action(|_: &ToggleRightPanel, _, _| {})
                .on_action(|_: &OpenFindReplace, _, _| {})
                .on_action(|_: &FindNext, _, _| {})
                .w(px(width))
                .h(px(height))
                .max_w_full()
                .max_h_full()
                .relative()
                .rounded(radius::lg())
                .overflow_hidden()
                .bg(theme.raised)
                .border_1()
                .border_color(theme.border_strong)
                .flex()
                .flex_col()
                .text_color(theme.text)
                .text_size(font::body())
                .line_height(font::body_line())
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_scroll(|_, _, cx| cx.stop_propagation());
        if picker.save() {
            card =
                card.child(
                    div()
                        .flex()
                        .flex_none()
                        .justify_center()
                        .items_center()
                        .gap(space::sm())
                        .pt(space::lg())
                        .px(space::lg())
                        .child(
                            div()
                                .text_size(font::headline())
                                .line_height(font::headline_line())
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(picker.title()),
                        )
                        .child(div().min_w_0().w(px(340.)).child(
                            TextField::new("picker-filename", fields.name.clone()).w_full(),
                        )),
                );
        }
        if picker.legacy_save() {
            card = card.child(
                div()
                    .flex_1()
                    .p(space::xl())
                    .text_color(theme.text_secondary)
                    .child(tr!("files.copy_path")),
            );
        } else {
            card = card
                .child(picker.toolbar(width, theme, cx))
                .child(h_divider(theme.border))
                .child(
                    div()
                        .flex()
                        .flex_1()
                        .min_h_0()
                        .when(sidebar, |e| {
                            e.child(picker.sidebar(theme, cx))
                                .child(v_divider(theme.border))
                        })
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .child(picker.browser(body_width, theme, cx))
                                .child(h_divider(theme.border))
                                .child(picker.path_bar(body_width, theme, cx)),
                        ),
                );
        }
        if picker.sheet.is_none()
            && let Some(error) = &picker.error
        {
            card = card.child(
                div()
                    .px(space::lg())
                    .pb(space::sm())
                    .child(Alert::error("picker-error", error.clone()).small()),
            );
        }
        card = card
            .child(h_divider(theme.border))
            .child(picker.footer(width, body_width, theme, cx));
        if picker.quick_look {
            card = card.children(picker.look_overlay(width, theme, cx));
        }
        card = card.children(picker.sheet_view(theme, cx));
        let layer = div()
            .id("host-picker")
            .absolute()
            .inset_0()
            .occlude()
            .bg(tokens::scrim::modal(&theme))
            .flex()
            .items_center()
            .justify_center()
            .child(card);
        Some(gpui::deferred(layer).with_priority(6).into_any_element())
    }

    fn picker_search_arrow(&mut self, key: &str, window: &Window, cx: &mut Context<Self>) {
        if self.host_picker.as_ref().is_some_and(|p| {
            p.sheet.is_none()
                && p.fields
                    .as_ref()
                    .is_some_and(|f| f.filter.read(cx).focus_handle(cx).is_focused(window))
        }) {
            self.move_picker_selection(key, false, cx);
            cx.stop_propagation();
        }
    }
}
