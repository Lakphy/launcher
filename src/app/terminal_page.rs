//! Standalone Terminal page reachable from the home left sidebar.
//!
//! Hosts one or more daemon-backed Ghostty (or local fallback) terminal tabs,
//! with a scrollable tab strip in the top titlebar, quick new-tab creation in
//! home or project directories, and standard terminal tab shortcuts.

use std::path::{Path, PathBuf};

use super::*;
#[cfg(launcher_ghostty)]
use launcher_client::{Command, ResponsePayload, TerminalInfo};

const TERMINAL_TAB_SCROLL_FADE_WIDTH: f32 = 24.0;

pub(super) struct TerminalPageTab {
    pub(super) id: Uuid,
    pub(super) cwd: PathBuf,
    pub(super) view: Entity<TerminalView>,
}

pub(super) struct TerminalPageState {
    pub(super) tabs: Vec<TerminalPageTab>,
    pub(super) active_tab: Option<usize>,
    pub(super) tabs_scroll_handle: ScrollHandle,
    pub(super) pending_tab_reveal: Option<usize>,
    pub(super) pending_focus: Option<Uuid>,
    #[cfg(launcher_ghostty)]
    pub(super) directory_terminals: QueryCache<PathBuf, Result<Vec<TerminalInfo>, String>>,
}

impl TerminalPageState {
    pub(super) fn new() -> Self {
        Self {
            tabs: Vec::new(),
            active_tab: None,
            tabs_scroll_handle: ScrollHandle::new(),
            pending_tab_reveal: None,
            pending_focus: None,
            #[cfg(launcher_ghostty)]
            directory_terminals: QueryCache::new(4),
        }
    }

    pub(super) fn active_tab_id(&self) -> Option<Uuid> {
        self.active_tab
            .and_then(|index| self.tabs.get(index))
            .map(|tab| tab.id)
    }

    #[cfg(launcher_ghostty)]
    pub(super) fn view_by_id(&self, id: Uuid) -> Option<&Entity<TerminalView>> {
        self.tabs
            .iter()
            .find(|tab| tab.id == id)
            .map(|tab| &tab.view)
    }

    #[cfg(launcher_ghostty)]
    pub(super) fn index_of_daemon_terminal(&self, daemon_id: Uuid, cx: &App) -> Option<usize> {
        self.tabs
            .iter()
            .position(|tab| tab.view.read(cx).daemon_terminal_id() == daemon_id)
    }
}

fn active_tab_after_close(
    active: Option<usize>,
    removed: usize,
    remaining: usize,
) -> Option<usize> {
    let last = remaining.checked_sub(1)?;
    let active = active?;
    let next = if active > removed {
        active - 1
    } else if active == removed {
        removed.min(last)
    } else {
        active
    };
    Some(next.min(last))
}

fn step_tab_index(active: Option<usize>, len: usize, delta: isize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let current = active.unwrap_or(0).min(len - 1) as isize;
    let next = (current + delta).rem_euclid(len as isize) as usize;
    Some(next)
}

/// 1..=8 map directly to their 0-based slot; 9 jumps to the last tab, matching
/// macOS Terminal, Ghostty, and browser conventions.
fn resolve_tab_select_index(one_based_slot: usize, tab_count: usize) -> Option<usize> {
    if tab_count == 0 || one_based_slot == 0 {
        return None;
    }
    if one_based_slot == 9 {
        return Some(tab_count - 1);
    }
    let index = one_based_slot - 1;
    (index < tab_count).then_some(index)
}

fn fallback_tab_label(cwd: &Path, home: Option<&Path>) -> String {
    if home.is_some_and(|home| home == cwd) {
        return "~".to_owned();
    }
    cwd.file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| tr!("right_panel.terminal"))
}

fn terminal_tab_fade_safe_offset(
    current_offset: Pixels,
    max_offset: Pixels,
    item_left: Pixels,
    item_right: Pixels,
    viewport_left: Pixels,
    viewport_right: Pixels,
) -> Pixels {
    let inset = px(TERMINAL_TAB_SCROLL_FADE_WIDTH);
    let mut offset = current_offset;
    let visible_left = item_left + offset;
    let visible_right = item_right + offset;
    if visible_left < viewport_left + inset {
        offset += viewport_left + inset - visible_left;
    } else if visible_right > viewport_right - inset {
        offset -= visible_right - (viewport_right - inset);
    }
    offset.clamp(-max_offset, px(0.0))
}

fn terminal_tab_scroll_reveal_guard(
    scroll_handle: ScrollHandle,
    tab_index: usize,
    launcher: WeakEntity<Launcher>,
) -> impl IntoElement {
    canvas(
        move |_, window, _| {
            if let Some(item) = scroll_handle.bounds_for_item(tab_index) {
                let viewport = scroll_handle.bounds();
                let offset = scroll_handle.offset();
                let safe_offset = terminal_tab_fade_safe_offset(
                    offset.x,
                    scroll_handle.max_offset().x,
                    item.left(),
                    item.right(),
                    viewport.left(),
                    viewport.right(),
                );
                if safe_offset != offset.x {
                    scroll_handle.set_offset(point(safe_offset, offset.y));
                }
            }

            window.on_next_frame(move |_, cx| {
                let _ = launcher.update(cx, |this, cx| {
                    if this.terminal_page.pending_tab_reveal == Some(tab_index) {
                        this.terminal_page.pending_tab_reveal = None;
                        cx.notify();
                    }
                });
            });
        },
        |_, _, _, _| {},
    )
    .absolute()
    .size_full()
}

impl Launcher {
    #[cfg(launcher_ghostty)]
    pub(super) fn terminal_view_by_id(&self, id: Uuid) -> Option<&Entity<TerminalView>> {
        self.right_panel_terminals
            .get(&id)
            .or_else(|| self.terminal_page.view_by_id(id))
    }

    #[cfg(launcher_ghostty)]
    pub(super) fn has_open_daemon_terminal(&self, daemon_id: Uuid, cx: &App) -> bool {
        self.right_panel_terminals
            .values()
            .any(|view| view.read(cx).daemon_terminal_id() == daemon_id)
            || self
                .terminal_page
                .index_of_daemon_terminal(daemon_id, cx)
                .is_some()
    }

    fn terminal_page_default_cwd(&self) -> PathBuf {
        if !self.daemon.is_remote() {
            if let Some(home) = &self.home_directory {
                return home.clone();
            }
            if let Some(workspace) = self.selected_workspace_path() {
                return workspace.to_path_buf();
            }
            if let Ok(current) = std::env::current_dir() {
                return current;
            }
            return PathBuf::from("/");
        }

        if let Some(workspace) = self.selected_workspace_path() {
            return workspace.to_path_buf();
        }
        if let Some(project) = self
            .state
            .projects
            .iter()
            .find(|project| !project.is_projectless())
            .or_else(|| self.state.projects.first())
        {
            return project.path.clone();
        }
        PathBuf::from(".")
    }

    fn terminal_page_new_tab_cwd(&self) -> PathBuf {
        self.terminal_page
            .active_tab
            .and_then(|index| self.terminal_page.tabs.get(index))
            .map(|tab| tab.cwd.clone())
            .unwrap_or_else(|| self.terminal_page_default_cwd())
    }

    pub(super) fn ensure_terminal_page_open(&mut self, cx: &mut Context<Self>) {
        if self.terminal_page.tabs.is_empty() {
            let cwd = self.terminal_page_default_cwd();
            self.open_terminal_page_tab(cwd, cx);
        } else {
            self.terminal_page.pending_focus = self.terminal_page.active_tab_id();
        }
    }

    pub(super) fn open_terminal_page_tab(&mut self, cwd: PathBuf, cx: &mut Context<Self>) {
        #[cfg(not(launcher_ghostty))]
        if self.daemon.is_remote() {
            self.show_toast(tr!("right_panel.terminal_unavailable"));
            return;
        }

        let id = Uuid::new_v4();
        #[cfg(launcher_ghostty)]
        let view = {
            self.terminal_page.directory_terminals.invalidate(&cwd);
            let view = cx.new(|cx| {
                TerminalView::new(cwd.clone(), id, None, self.daemon.clone(), cx)
            });
            // Ghostty only notifies on rare metadata/status changes (never on
            // PTY output bytes), so observing keeps tab titles live at zero
            // steady-state cost.
            cx.observe(&view, |_, _, cx| cx.notify()).detach();
            view
        };
        #[cfg(not(launcher_ghostty))]
        let view = cx.new(|cx| TerminalView::new(cwd.clone(), cx));

        let index = self.terminal_page.tabs.len();
        self.terminal_page.tabs.push(TerminalPageTab { id, cwd, view });
        self.terminal_page.active_tab = Some(index);
        self.terminal_page.pending_tab_reveal = Some(index);
        self.terminal_page.pending_focus = Some(id);
        cx.notify();
    }

    #[cfg(launcher_ghostty)]
    fn attach_terminal_page_session(&mut self, info: &TerminalInfo, cx: &mut Context<Self>) {
        if let Some(index) = self
            .terminal_page
            .index_of_daemon_terminal(info.terminal_id, cx)
        {
            self.terminal_page.active_tab = Some(index);
            self.terminal_page.pending_tab_reveal = Some(index);
            self.terminal_page.pending_focus = self.terminal_page.active_tab_id();
            cx.notify();
            return;
        }
        if self.has_open_daemon_terminal(info.terminal_id, cx) {
            self.show_toast(tr!("right_panel.terminal_open_elsewhere"));
            return;
        }
        let id = info.terminal_id;
        let view = cx.new(|cx| {
            TerminalView::new(
                info.cwd.clone(),
                id,
                Some(info.runtime_id),
                self.daemon.clone(),
                cx,
            )
        });
        cx.observe(&view, |_, _, cx| cx.notify()).detach();
        let index = self.terminal_page.tabs.len();
        self.terminal_page.tabs.push(TerminalPageTab {
            id,
            cwd: info.cwd.clone(),
            view,
        });
        self.terminal_page.active_tab = Some(index);
        self.terminal_page.pending_tab_reveal = Some(index);
        self.terminal_page.pending_focus = Some(id);
        cx.notify();
    }

    #[cfg(launcher_ghostty)]
    fn refresh_terminal_page_directory(&mut self, cwd: PathBuf, cx: &mut Context<Self>) {
        if self.terminal_page.directory_terminals.is_loading(&cwd) {
            return;
        }
        self.terminal_page.directory_terminals.invalidate(&cwd);
        let Query::Missing(token) = self.terminal_page.directory_terminals.read(&cwd) else {
            return;
        };
        let daemon = self.daemon.clone();
        cx.spawn(async move |weak, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let client = daemon.client();
                    if !client
                        .daemon_info()
                        .capabilities
                        .iter()
                        .any(|cap| cap == "terminalV2")
                    {
                        return Err(tr!("right_panel.terminal_unsupported"));
                    }
                    match client.request(Uuid::nil(), Uuid::nil(), Command::ListTerminals { cwd }) {
                        Ok(ResponsePayload::TerminalList { terminals }) => Ok(terminals),
                        Err(error) => Err(error.to_string()),
                        _ => Err(tr!("terminal.transport_failed")),
                    }
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.terminal_page.directory_terminals.fulfill(token, result) {
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn select_terminal_page_tab(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.terminal_page.tabs.get(index) else {
            return;
        };
        let id = tab.id;
        let focus = tab.view.read(cx).focus_handle(cx);
        self.terminal_page.active_tab = Some(index);
        self.terminal_page.pending_tab_reveal = Some(index);
        self.terminal_page.pending_focus = Some(id);
        window.focus(&focus, cx);
        cx.notify();
    }

    pub(super) fn close_terminal_page_tab(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if index >= self.terminal_page.tabs.len() {
            return;
        }
        let removed = self.terminal_page.tabs.remove(index);
        #[cfg(launcher_ghostty)]
        {
            self.terminal_page.directory_terminals.invalidate(&removed.cwd);
            if self.visible_terminal == Some(removed.id) {
                removed
                    .view
                    .update(cx, |view, cx| view.set_visible(false, window, cx));
                self.visible_terminal = None;
            }
        }
        drop(removed);

        let closed_active = self.terminal_page.active_tab == Some(index);
        let next = active_tab_after_close(
            self.terminal_page.active_tab,
            index,
            self.terminal_page.tabs.len(),
        );
        self.terminal_page.active_tab = next;
        if let Some(next_index) = next {
            self.terminal_page.pending_tab_reveal = Some(next_index);
            if closed_active {
                self.focus_active_terminal_page_tab(window, cx);
            }
        } else {
            self.terminal_page.pending_tab_reveal = None;
            self.terminal_page.pending_focus = None;
            window.focus(&self.page_focus, cx);
        }
        cx.notify();
    }

    pub(super) fn focus_active_terminal_page_tab(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = self
            .terminal_page
            .active_tab
            .and_then(|index| self.terminal_page.tabs.get(index))
        {
            let focus = tab.view.read(cx).focus_handle(cx);
            self.terminal_page.pending_focus = None;
            window.focus(&focus, cx);
        } else {
            self.terminal_page.pending_focus = None;
            window.focus(&self.page_focus, cx);
        }
    }

    pub(super) fn terminal_new_tab_action(
        &mut self,
        _: &TerminalNewTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_page != Some(AppPage::Terminal) {
            return;
        }
        let cwd = self.terminal_page_new_tab_cwd();
        self.open_terminal_page_tab(cwd, cx);
        self.focus_active_terminal_page_tab(window, cx);
    }

    pub(super) fn terminal_prev_tab_action(
        &mut self,
        _: &TerminalPrevTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_page != Some(AppPage::Terminal) {
            return;
        }
        if let Some(next) = step_tab_index(
            self.terminal_page.active_tab,
            self.terminal_page.tabs.len(),
            -1,
        ) {
            self.select_terminal_page_tab(next, window, cx);
        }
    }

    pub(super) fn terminal_next_tab_action(
        &mut self,
        _: &TerminalNextTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_page != Some(AppPage::Terminal) {
            return;
        }
        if let Some(next) = step_tab_index(
            self.terminal_page.active_tab,
            self.terminal_page.tabs.len(),
            1,
        ) {
            self.select_terminal_page_tab(next, window, cx);
        }
    }

    pub(super) fn terminal_select_tab_slot(
        &mut self,
        one_based_slot: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_page != Some(AppPage::Terminal) {
            return;
        }
        if let Some(index) =
            resolve_tab_select_index(one_based_slot, self.terminal_page.tabs.len())
        {
            self.select_terminal_page_tab(index, window, cx);
        }
    }

    fn navigate_terminal_page_tabs(
        &mut self,
        current: usize,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.modifiers.modified() {
            return;
        }
        let len = self.terminal_page.tabs.len();
        if len == 0 {
            return;
        }
        let last = len - 1;
        let next = match event.keystroke.key.as_str() {
            "home" => 0,
            "end" => last,
            "left" => current.checked_sub(1).unwrap_or(last),
            "right" => (current + 1) % len,
            "escape" => {
                self.focus_active_terminal_page_tab(window, cx);
                cx.stop_propagation();
                return;
            }
            _ => return,
        };
        self.terminal_page.pending_tab_reveal = Some(next);
        let focus = self.transcript_control_focus(format!("terminal-page-tab-{next}"), cx);
        window.focus(&focus, cx);
        cx.stop_propagation();
        cx.notify();
    }

    fn render_terminal_page_new_tab_menu(&self, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        let new_tab_tooltip = format!(
            "{} ({})",
            tr!("terminal.new_tab"),
            crate::platform::primary_shortcut("⌘T", "Ctrl+T")
        );
        let add_button = icon_button("terminal-page-new-tab", "icons/plus.svg", theme)
            .track_focus(&self.transcript_control_focus("terminal-page-new-tab", cx))
            .tab_index(0)
            .tab_stop(true)
            .tooltip(Tooltip::text(new_tab_tooltip))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_activation(cx, |this, window, cx| {
                let cwd = this.terminal_page_new_tab_cwd();
                this.open_terminal_page_tab(cwd, cx);
                this.focus_active_terminal_page_tab(window, cx);
            });

        let weak = cx.entity().downgrade();
        let active_cwd = self
            .terminal_page
            .active_tab
            .and_then(|index| self.terminal_page.tabs.get(index))
            .map(|tab| tab.cwd.clone());
        let home_dir = (!self.daemon.is_remote())
            .then(|| self.home_directory.clone())
            .flatten();
        let projects = self
            .state
            .projects
            .iter()
            .filter(|project| !project.is_projectless())
            .map(|project| (project.display_name(), project.path.clone()))
            .collect::<Vec<_>>();
        let handle = self.menu_handle("terminal-page-directory-menu", cx);
        let picker = dropdown_menu(
            icon_button("terminal-page-new-in-dir", "icons/chevron-down.svg", theme)
                .tooltip(Tooltip::text(tr!("terminal.new_tab_in"))),
            "terminal-page-directory-menu",
            &handle,
            MenuAlign::BelowLeft,
            move |_| {
                let mut items = Vec::new();
                if let Some(home) = home_dir.clone() {
                    let selected = active_cwd.as_deref() == Some(home.as_path());
                    let weak = weak.clone();
                    items.push(
                        MenuItem::new(tr!("terminal.home_directory"), move |_, cx| {
                            let _ = weak.update(cx, |this, cx| {
                                this.open_terminal_page_tab(home.clone(), cx);
                            });
                        })
                        .icon("icons/terminal.svg")
                        .selected(selected),
                    );
                }
                if !projects.is_empty() && !items.is_empty() {
                    items.push(MenuItem::Separator);
                }
                for (name, path) in &projects {
                    let selected = active_cwd.as_deref() == Some(path.as_path());
                    let weak = weak.clone();
                    let path = path.clone();
                    items.push(
                        MenuItem::new(name.clone(), move |_, cx| {
                            let _ = weak.update(cx, |this, cx| {
                                this.open_terminal_page_tab(path.clone(), cx);
                            });
                        })
                        .icon("icons/folder.svg")
                        .selected(selected),
                    );
                }
                items
            },
        );

        let has_picker_options = (!self.daemon.is_remote() && self.home_directory.is_some())
            || self
                .state
                .projects
                .iter()
                .any(|project| !project.is_projectless());

        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(2.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(add_button)
            .when(has_picker_options, |row| row.child(picker))
    }

    pub(super) fn render_terminal_page_titlebar(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let theme = Theme::current(cx);
        let active_tab = self.terminal_page.active_tab;
        let right_window_controls = self.render_client_window_controls(
            super::window_chrome::WindowControlSide::Right,
            window,
            cx,
        );
        let leading_inset = if self.sidebar_visible {
            px((TRAFFIC_LIGHT_CLEARANCE - self.sidebar_rendered_width).max(0.0))
        } else {
            px(6.0)
        };

        let mut tabs = div()
            .id("terminal-page-tabs")
            .h_full()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(4.0))
            .overflow_x_scroll()
            .track_scroll(&self.terminal_page.tabs_scroll_handle);

        for (index, tab) in self.terminal_page.tabs.iter().enumerate() {
            let active = active_tab == Some(index);
            let view = tab.view.read(cx);
            let label = SharedString::from(
                view.custom_title()
                    .map(str::to_owned)
                    .unwrap_or_else(|| fallback_tab_label(&tab.cwd, self.home_directory.as_deref())),
            );
            let path_display = super::settings::abbreviate_home_path(
                &tab.cwd,
                self.home_directory.as_deref(),
            );
            let tooltip_text = if view.custom_title().is_some() {
                format!("{label} · {path_display}")
            } else {
                path_display
            };
            let status_dot = if view.is_exited() {
                Some(theme.text_tertiary)
            } else if view.is_reconnecting() || view.is_read_only() {
                Some(theme.warning)
            } else {
                None
            };
            let close_title = if view.detaches_on_close() {
                tr!("web.terminal_detach")
            } else {
                tr!("right_panel.close_tab", title = label.clone())
            };
            let focus = self.transcript_control_focus(format!("terminal-page-tab-{index}"), cx);
            let close_focus =
                self.transcript_control_focus(format!("close-terminal-page-tab-{index}"), cx);

            tabs = tabs.child(
                div()
                    .id(("terminal-page-tab", index))
                    .track_focus(&focus)
                    .tab_index(0)
                    .tab_stop(true)
                    .tooltip(Tooltip::text(tooltip_text))
                    .on_key_down(cx.listener(move |this, event, window, cx| {
                        this.navigate_terminal_page_tabs(index, event, window, cx);
                    }))
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .focus_visible(|style| style.border_color(theme.accent))
                    .h(tokens::size::control_md())
                    .min_w(px(110.0))
                    .max_w(px(200.0))
                    .px(tokens::space::sm())
                    .rounded(tokens::radius::sm())
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_mouse_down(
                        MouseButton::Middle,
                        cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.close_terminal_page_tab(index, window, cx);
                        }),
                    )
                    .when(active, |element| {
                        element.bg(theme.surface).border_color(theme.border)
                    })
                    .when(!active, |element| {
                        element.hover(|element| element.bg(theme.overlay))
                    })
                    .child(icon(
                        "icons/terminal.svg",
                        tokens::size::ICON_SM,
                        if active {
                            theme.text
                        } else {
                            theme.text_secondary
                        },
                    ))
                    .when_some(status_dot, |element, color| {
                        element.child(div().size(px(6.0)).flex_none().rounded_full().bg(color))
                    })
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_size(tokens::font::subhead())
                            .when(active, |el| el.font_weight(FontWeight::MEDIUM))
                            .text_color(if active {
                                theme.text
                            } else {
                                theme.text_secondary
                            })
                            .child(label),
                    )
                    .child(
                        div()
                            .id(("close-terminal-page-tab", index))
                            .track_focus(&close_focus)
                            .tab_index(0)
                            .tab_stop(true)
                            .tooltip(Tooltip::text(close_title))
                            .border_1()
                            .border_color(gpui::transparent_black())
                            .focus_visible(|style| style.border_color(theme.accent))
                            .flex_none()
                            .size(tokens::size::control_xs())
                            .rounded(tokens::radius::xs())
                            .flex()
                            .items_center()
                            .justify_center()
                            .hover(|element| element.bg(theme.overlay_strong))
                            .child(icon(
                                "icons/x.svg",
                                tokens::size::ICON_XS,
                                theme.text_tertiary,
                            ))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_activation(cx, move |this, window, cx| {
                                this.close_terminal_page_tab(index, window, cx);
                            }),
                    )
                    .on_activation(cx, move |this, window, cx| {
                        if this.terminal_page.active_tab != Some(index) {
                            this.select_terminal_page_tab(index, window, cx);
                        } else {
                            this.focus_active_terminal_page_tab(window, cx);
                        }
                    }),
            );
        }

        let tab_strip = div()
            .relative()
            .h_full()
            .min_w_0()
            .flex_shrink(1.0)
            .overflow_hidden()
            .pl(leading_inset)
            .child(tabs)
            .when_some(
                self.terminal_page.pending_tab_reveal,
                |element, tab_index| {
                    element.child(terminal_tab_scroll_reveal_guard(
                        self.terminal_page.tabs_scroll_handle.clone(),
                        tab_index,
                        cx.entity().downgrade(),
                    ))
                },
            );

        div()
            .id("window-header")
            .h(tokens::size::titlebar_height())
            .flex_none()
            .flex()
            .items_center()
            .gap(px(4.0))
            .pr(tokens::size::window_edge_inset())
            .when(!self.sidebar_visible, |bar| {
                bar.child(self.render_titlebar_nav_cluster(window, cx))
            })
            .when(self.terminal_page.tabs.is_empty(), |bar| {
                bar.child(
                    self.window_drag_region(
                        div()
                            .id("terminal-empty-title-drag")
                            .h_full()
                            .pl(px(14.0
                                + (TRAFFIC_LIGHT_CLEARANCE - self.sidebar_rendered_width)
                                    .max(0.0)))
                            .flex()
                            .items_center()
                            .gap(px(7.0))
                            .child(
                                div()
                                    .text_size(tokens::font::body())
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .child(tr_cow!("right_panel.terminal")),
                            ),
                        cx,
                    ),
                )
            })
            .when(!self.terminal_page.tabs.is_empty(), |bar| {
                bar.child(tab_strip)
            })
            .child(self.render_terminal_page_new_tab_menu(cx))
            .child(
                self.window_drag_region(
                    div()
                        .id("terminal-header-center-drag-region")
                        .h_full()
                        .flex_1()
                        .min_w(px(24.0)),
                    cx,
                ),
            )
            .when(self.fps_counter_visible, |bar| {
                bar.child(self.render_fps_counter(cx))
            })
            .children(right_window_controls)
    }

    #[cfg(launcher_ghostty)]
    fn render_terminal_page_daemon_sessions(&self, cx: &mut Context<Self>) -> Div {
        let cwd = self.terminal_page_default_cwd();
        let theme = Theme::current(cx);
        let loading = self.terminal_page.directory_terminals.is_loading(&cwd);
        let entries = self.terminal_page.directory_terminals.peek(&cwd);
        let refresh_cwd = cwd.clone();

        let mut section = div()
            .w_full()
            .max_w(px(360.0))
            .mt(tokens::space::md())
            .flex()
            .flex_col()
            .items_center()
            .gap(sp(6.0))
            .text_size(tokens::font::subhead())
            .text_color(theme.text_secondary)
            .child(
                button(
                    "terminal-page-list-daemon",
                    ButtonVariant::Secondary,
                    ButtonSize::Sm,
                    loading,
                    &theme,
                )
                .track_focus(&self.transcript_control_focus("terminal-page-list-daemon", cx))
                .tab_stop(true)
                .child(if loading {
                    tr!("right_panel.terminal_loading")
                } else if entries.is_some() {
                    tr!("right_panel.terminal_refresh")
                } else {
                    tr!("terminal.running_sessions")
                })
                .on_activation(cx, move |this, _, cx| {
                    this.refresh_terminal_page_directory(refresh_cwd.clone(), cx);
                }),
            );

        if let Some(entries) = entries {
            let items = match entries.as_ref() {
                Err(message) => {
                    return section.child(div().text_color(theme.danger).child(message.clone()));
                }
                Ok(items) => items,
            };
            if items.is_empty() {
                return section.child(tr!("right_panel.terminal_none"));
            }
            for item in items {
                let item = item.clone();
                let key = format!("terminal-page-attach-{}", item.terminal_id);
                let focus = self.transcript_control_focus(key.clone(), cx);
                let status = if item.exited {
                    tr!("terminal.process_exited")
                } else if item.has_writer {
                    tr!("right_panel.terminal_watch")
                } else {
                    tr!("right_panel.terminal_resume")
                };
                let short = item.terminal_id.simple().to_string();
                section = section.child(
                    button(
                        SharedString::from(key),
                        ButtonVariant::Ghost,
                        ButtonSize::Md,
                        false,
                        &theme,
                    )
                    .w_full()
                    .track_focus(&focus)
                    .tab_stop(true)
                    .justify_between()
                    .child(format!("{}  ·  {} × {}", &short[..8], item.cols, item.rows))
                    .child(status)
                    .on_activation(cx, move |this, _, cx| {
                        this.attach_terminal_page_session(&item, cx);
                    }),
                );
            }
        }
        section
    }

    fn render_terminal_page_empty_state(&self, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        let content = div()
            .flex()
            .flex_col()
            .items_center()
            .gap(sp(10.0))
            .max_w(px(360.0))
            .child(
                div()
                    .size(px(44.0))
                    .rounded(tokens::radius::md())
                    .bg(theme.overlay)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon("icons/terminal.svg", 22.0, theme.text_secondary)),
            )
            .child(
                div()
                    .text_size(tokens::font::title())
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .child(tr_cow!("terminal.empty_title")),
            )
            .child(
                div()
                    .text_center()
                    .text_size(tokens::font::subhead())
                    .line_height(tokens::font::subhead_line())
                    .text_color(theme.text_tertiary)
                    .child(tr_cow!("terminal.empty_description")),
            )
            .child(
                button(
                    "terminal-page-empty-new",
                    ButtonVariant::Primary,
                    ButtonSize::Md,
                    false,
                    &theme,
                )
                .mt(px(4.0))
                .track_focus(&self.transcript_control_focus("terminal-page-empty-new", cx))
                .tab_stop(true)
                .child(icon("icons/plus.svg", tokens::size::ICON_SM, theme.on_inverse))
                .child(format!(
                    "{} ({})",
                    tr!("terminal.new_tab"),
                    crate::platform::primary_shortcut("⌘T", "Ctrl+T")
                ))
                .on_activation(cx, |this, window, cx| {
                    let cwd = this.terminal_page_default_cwd();
                    this.open_terminal_page_tab(cwd, cx);
                    this.focus_active_terminal_page_tab(window, cx);
                }),
            );

        #[cfg(launcher_ghostty)]
        let content = content.child(self.render_terminal_page_daemon_sessions(cx));

        div()
            .track_focus(&self.page_focus)
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .px(tokens::space::lg())
            .child(content)
    }

    pub(super) fn render_terminal_page_surface(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let theme = Theme::current(cx);
        let active_tab = self
            .terminal_page
            .active_tab
            .and_then(|index| self.terminal_page.tabs.get(index));

        if let Some(tab) = active_tab
            && self.terminal_page.pending_focus == Some(tab.id)
        {
            let focus = tab.view.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
            self.terminal_page.pending_focus = None;
        }

        let body = if let Some(tab) = active_tab {
            let view = tab.view.clone();
            #[cfg(not(launcher_ghostty))]
            {
                let width = self.chat_viewport_width(window);
                view.update(cx, |terminal, _| terminal.set_panel_width(width));
            }
            view.into_any_element()
        } else {
            self.render_terminal_page_empty_state(cx).into_any_element()
        };

        div()
            .id("main-floating-surface")
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .bg(theme.surface)
            .rounded(tokens::radius::lg())
            .border_1()
            .border_color(theme.border)
            .overflow_hidden()
            .relative()
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_terminal_tab_selects_sensible_neighbor() {
        assert_eq!(active_tab_after_close(Some(0), 0, 0), None);
        assert_eq!(active_tab_after_close(Some(0), 0, 2), Some(0));
        assert_eq!(active_tab_after_close(Some(1), 1, 2), Some(1));
        assert_eq!(active_tab_after_close(Some(2), 2, 2), Some(1));
        assert_eq!(active_tab_after_close(Some(2), 0, 2), Some(1));
        assert_eq!(active_tab_after_close(Some(0), 2, 2), Some(0));
    }

    #[test]
    fn stepping_terminal_tabs_wraps_around() {
        assert_eq!(step_tab_index(None, 0, 1), None);
        assert_eq!(step_tab_index(Some(0), 3, 1), Some(1));
        assert_eq!(step_tab_index(Some(2), 3, 1), Some(0));
        assert_eq!(step_tab_index(Some(0), 3, -1), Some(2));
        assert_eq!(step_tab_index(Some(1), 3, -1), Some(0));
    }

    #[test]
    fn numeric_tab_shortcuts_map_slots_and_last_tab() {
        assert_eq!(resolve_tab_select_index(1, 0), None);
        assert_eq!(resolve_tab_select_index(1, 3), Some(0));
        assert_eq!(resolve_tab_select_index(3, 3), Some(2));
        assert_eq!(resolve_tab_select_index(4, 3), None);
        assert_eq!(resolve_tab_select_index(9, 3), Some(2));
        assert_eq!(resolve_tab_select_index(9, 12), Some(11));
    }

    #[test]
    fn fallback_tab_label_uses_tilde_for_home_and_basename_otherwise() {
        let home = Path::new("/Users/tester");
        assert_eq!(fallback_tab_label(home, Some(home)), "~");
        assert_eq!(
            fallback_tab_label(Path::new("/Users/tester/projects/launcher"), Some(home)),
            "launcher"
        );
    }
}
