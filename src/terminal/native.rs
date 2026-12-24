//! The macOS terminal is an AppKit view with a daemon-owned shell. AppKit owns
//! text input and rendering. GPUI owns the toolbar, tab and focus lifecycle.
mod connection;
mod ghostty;
mod status;

use std::path::{Path, PathBuf};
use std::rc::Rc;

use connection::{Action, Connection, Status, Update};
use futures::{StreamExt, channel::mpsc};
use ghostty::{GhosttyEvent, GhosttyHost};
use gpui::{
    App, Context, EventEmitter, FocusHandle, Focusable, IntoElement, Render, Subscription, Window,
    canvas, div, prelude::*, px,
};
use launcher_client::DaemonSupervisor;
use uuid::Uuid;

use crate::theme::Theme;
use crate::ui::tokens;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TerminalViewEvent {
    Focused,
    OpenLink(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TerminalCorners {
    pub top_left: bool,
    pub top_right: bool,
    pub bottom_left: bool,
    pub bottom_right: bool,
}

impl Default for TerminalCorners {
    fn default() -> Self {
        Self {
            top_left: true,
            top_right: true,
            bottom_left: true,
            bottom_right: true,
        }
    }
}

pub(crate) struct TerminalView {
    cwd: PathBuf,
    terminal_id: Uuid,
    existing: Option<Uuid>,
    daemon: DaemonSupervisor,
    host: Option<Rc<GhosttyHost>>,
    connection: Option<Connection>,
    focus: FocusHandle,
    clear_focus: FocusHandle,
    control_focus: FocusHandle,
    terminate_focus: FocusHandle,
    restart_focus: FocusHandle,
    subscriptions: Vec<Subscription>,
    visible: bool,
    mounting: bool,
    status: Status,
    title: String,
    gap: bool,
    error: Option<String>,
    last_size: Option<(u16, u16)>,
    corners: TerminalCorners,
    pane_focused_hint: Option<bool>,
}

impl TerminalView {
    pub fn new(
        cwd: PathBuf,
        terminal_id: Uuid,
        existing: Option<Uuid>,
        daemon: DaemonSupervisor,
        tab_focus: Option<FocusHandle>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            cwd,
            terminal_id,
            existing,
            daemon,
            host: None,
            connection: None,
            focus: tab_focus.unwrap_or_else(|| cx.focus_handle()),
            clear_focus: cx.focus_handle(),
            control_focus: cx.focus_handle(),
            terminate_focus: cx.focus_handle(),
            restart_focus: cx.focus_handle(),
            subscriptions: Vec::new(),
            visible: false,
            mounting: false,
            status: Status::Connecting,
            title: String::new(),
            gap: false,
            error: None,
            last_size: None,
            corners: TerminalCorners::default(),
            pane_focused_hint: None,
        }
    }

    pub fn set_corners(&mut self, corners: TerminalCorners) {
        self.corners = corners;
    }

    /// Highlight state for multi-pane split tabs (`None` for single-pane tabs).
    pub fn set_pane_focused_hint(&mut self, focused: Option<bool>) {
        self.pane_focused_hint = focused;
    }

    pub fn working_directory(&self) -> &Path {
        &self.cwd
    }

    pub fn daemon_terminal_id(&self) -> Uuid {
        self.terminal_id
    }

    pub fn refresh_localized_text(&mut self, cx: &mut Context<Self>) {
        cx.notify();
    }

    pub fn detaches_on_close(&self) -> bool {
        matches!(
            self.status,
            Status::Connected { managed: true, .. } | Status::Reconnecting
        )
    }

    pub fn custom_title(&self) -> Option<&str> {
        (!self.title.is_empty()).then_some(self.title.as_str())
    }

    pub fn is_exited(&self) -> bool {
        matches!(self.status, Status::Exited(_))
    }

    pub fn is_reconnecting(&self) -> bool {
        matches!(self.status, Status::Reconnecting)
    }

    fn input_paused(&self) -> bool {
        self.host
            .as_ref()
            .is_some_and(|host| host.input_gate().generation().is_none())
    }

    pub fn is_read_only(&self) -> bool {
        self.input_paused()
            || matches!(
                self.status,
                Status::Connected {
                    writable: false,
                    ..
                }
            )
    }

    pub fn tab_label(&self) -> String {
        if self.title.is_empty() {
            tr!("right_panel.terminal")
        } else {
            self.title.clone()
        }
    }

    /// Only the foreground surface paints its native view. Hiding it
    /// preserves the native grid and keeps processing the stream off-thread.
    pub fn set_visible(&mut self, visible: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.visible == visible {
            return;
        }
        self.visible = visible;
        cx.notify();
        if let Some(host) = &self.host {
            host.set_visible(visible);
            self.focus_native(window, cx);
        } else if visible && !self.mounting {
            self.mounting = true;
            let weak = cx.weak_entity();
            window.defer(cx, move |window, cx| {
                let _ = weak.update(cx, |this, cx| {
                    this.mounting = false;
                    if this.visible {
                        this.mount(window, cx);
                    }
                });
            });
        }
    }

    fn mount(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (tx, mut events) = mpsc::unbounded();
        let dark = Theme::current(cx).is_dark;
        let host = match GhosttyHost::new(window, cx, dark, tx) {
            Ok(host) => Rc::new(host),
            Err(error) => {
                self.error = Some(error.to_string());
                cx.notify();
                return;
            }
        };
        host.set_visible(self.visible);
        self.host = Some(host);
        self.subscriptions
            .push(cx.on_focus(&self.focus, window, |this, window, cx| {
                this.focus_native(window, cx);
            }));
        // Clicking into Ghostty focuses its native view directly, so the
        // pane's focus event rides focus entering the grid at all.
        self.subscriptions
            .push(cx.on_focus_in(&self.focus, window, |_, _, cx| {
                cx.emit(TerminalViewEvent::Focused);
                cx.notify();
            }));
        self.subscriptions
            .push(cx.on_focus_out(&self.focus, window, |_, _, _, cx| cx.notify()));
        self.focus_native(window, cx);
        cx.spawn_in(window, async move |weak, cx| {
            while let Some(event) = events.next().await {
                if !matches!(
                    cx.update(|window, cx| weak.update(cx, |this, cx| {
                        this.native_event(event, window, cx);
                    })),
                    Ok(Ok(()))
                ) {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn start_connection(
        &mut self,
        cols: u16,
        rows: u16,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(host) = &self.host else { return };
        let (updates, mut state) = mpsc::unbounded();
        match Connection::start(
            self.daemon.clone(),
            self.terminal_id,
            self.existing,
            self.cwd.clone(),
            (cols, rows),
            host,
            updates,
        ) {
            Ok(connection) => self.connection = Some(connection),
            Err(error) => {
                self.error = Some(error.to_string());
                self.status = Status::Failed;
                cx.notify();
                return;
            }
        }
        self.focus_native(window, cx);
        let terminal_id = self.terminal_id;
        cx.spawn(async move |weak, cx| {
            while let Some(update) = state.next().await {
                if weak
                    .update(cx, |this, cx| {
                        // Ignore stale updates from an older connection after a restart.
                        if this.terminal_id != terminal_id {
                            return;
                        }
                        match update {
                            Update::State(status) => this.status = status,
                            Update::Gap => this.gap = true,
                            Update::InputInterrupted(detail) => {
                                if !this.input_paused() {
                                    return;
                                }
                                let mut message = tr!("terminal.input_interrupted");
                                if let Some(detail) = detail {
                                    message.push(' ');
                                    message.push_str(&detail);
                                }
                                this.error = Some(message);
                            }
                            Update::Failed(error) => {
                                this.error = Some(error);
                                this.status = Status::Failed;
                            }
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn restart(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.connection = None;
        self.terminal_id = Uuid::new_v4();
        self.existing = None;
        self.status = Status::Connecting;
        self.error = None;
        self.gap = false;
        self.title.clear();
        if let Some(host) = &self.host {
            host.input_gate().resume();
            host.clear_screen();
        }
        let (cols, rows) = self.last_size.unwrap_or((80, 24));
        self.start_connection(cols, rows, window, cx);
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn native_event(&mut self, event: GhosttyEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            GhosttyEvent::Ready { cols, rows } if self.connection.is_none() => {
                if cols > 0 && rows > 0 {
                    self.last_size = Some((cols, rows));
                }
                self.start_connection(cols, rows, window, cx);
            }
            GhosttyEvent::Ready { cols, rows } | GhosttyEvent::Resize { cols, rows } => {
                if cols > 0 && rows > 0 {
                    self.last_size = Some((cols, rows));
                    self.send(Action::Resize(cols, rows), cx);
                }
            }
            GhosttyEvent::Input(bytes, generation) => {
                // The worker toggles the writer gate synchronously with the
                // byte stream. A live query can precede the GPUI status update.
                if self
                    .host
                    .as_ref()
                    .is_some_and(|host| host.input_gate().generation() == Some(generation))
                {
                    self.send(Action::Input(bytes, generation), cx);
                }
            }
            GhosttyEvent::Title(title) => {
                self.title = title
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(160)
                    .collect();
                cx.notify();
            }
            GhosttyEvent::OpenUrl(value) => cx.emit(TerminalViewEvent::OpenLink(value)),
            GhosttyEvent::Error(error) => {
                self.error = Some(error);
                cx.notify();
            }
        }
    }

    fn send(&mut self, action: Action, cx: &mut Context<Self>) {
        let input = matches!(action, Action::Input(..));
        if let Some(connection) = &self.connection
            && !connection.send(action)
            && !matches!(self.status, Status::Exited(_) | Status::Failed)
        {
            self.error = Some(if input {
                tr!("terminal.input_rejected")
            } else {
                tr!("terminal.transport_failed")
            });
            cx.notify();
        }
    }
}

impl EventEmitter<TerminalViewEvent> for TerminalView {}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl TerminalView {
    /// The tab's handle stands for the terminal in GPUI's focus order; when
    /// it is focused, the keyboard belongs to Ghostty's native view inside.
    fn focus_native(&self, window: &mut Window, cx: &mut App) {
        if self.visible
            && let Some(host) = &self.host
            && self.focus.is_focused(window)
        {
            window.focus(&host.native.focus_handle(cx), cx);
        }
    }

    fn resume_input(&self) {
        if let Some(host) = &self.host {
            host.input_gate().resume();
        }
    }
    fn clear_screen(&self, _: &mut Context<Self>) {
        if let Some(host) = &self.host {
            host.clear_screen();
        }
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current(cx);
        let radius = tokens::radius::concentric(tokens::radius::LG, 1.0);
        let corners = self.corners;
        let status_bar = self.render_status_bar(cx);
        let note = self
            .error
            .clone()
            .or_else(|| self.gap.then(|| tr!("right_panel.terminal_gap")));
        let host = self.host.clone();
        let native = self
            .host
            .as_ref()
            .filter(|_| self.visible)
            .map(|host| host.native.clone());
        if let Some(native) = &native {
            native.set_background(theme.terminal, cx);
        }
        // Focus sits on the native view inside the grid, so the grid's own
        // `focus_visible` never matches; draw the same ring for focus within.
        let focus_ring =
            window.last_input_was_keyboard() && self.focus.contains_focused(window, cx);
        div()
            .id("ghostty-terminal")
            .key_context("Terminal")
            .on_action(cx.listener(|this, _: &crate::TerminalCopy, _, _| {
                if let Some(host) = &this.host {
                    host.copy();
                }
            }))
            .on_action(cx.listener(|this, _: &crate::TerminalPaste, _, _| {
                if matches!(this.status, Status::Connected { writable: true, .. })
                    && let Some(host) = &this.host
                {
                    host.paste();
                }
            }))
            .on_action(cx.listener(|this, _: &crate::TerminalSelectAll, _, _| {
                if let Some(host) = &this.host {
                    host.select_all();
                }
            }))
            .on_action(cx.listener(|this, _: &crate::TerminalClear, _, _| {
                if let Some(host) = &this.host {
                    host.clear_screen();
                }
            }))
            .on_action(cx.listener(|this, _: &crate::TerminalZoomIn, _, _| {
                if let Some(host) = &this.host {
                    host.zoom_in();
                }
            }))
            .on_action(cx.listener(|this, _: &crate::TerminalZoomOut, _, _| {
                if let Some(host) = &this.host {
                    host.zoom_out();
                }
            }))
            .on_action(cx.listener(|this, _: &crate::TerminalZoomReset, _, _| {
                if let Some(host) = &this.host {
                    host.zoom_reset();
                }
            }))
            .size_full()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .when(corners.top_left, |el| el.rounded_tl(px(radius)))
            .when(corners.top_right, |el| el.rounded_tr(px(radius)))
            .when(corners.bottom_left, |el| el.rounded_bl(px(radius)))
            .when(corners.bottom_right, |el| el.rounded_br(px(radius)))
            .bg(theme.terminal)
            .child(
                div()
                    .id("ghostty-grid")
                    .track_focus(&self.focus)
                    .tab_index(0)
                    .tab_stop(true)
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .relative()
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .focus_visible(|style| style.border_color(theme.accent))
                    .when(focus_ring, |grid| grid.border_color(theme.accent))
                    .child(
                        canvas(
                            move |_, _, _| {
                                if let Some(host) = &host {
                                    host.set_dark(theme.is_dark);
                                    host.set_top_corners(corners.top_left, corners.top_right);
                                }
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .inset_0(),
                    )
                    .children(native),
            )
            .when_some(note, |div, message| {
                div.child(
                    gpui::div()
                        .w_full()
                        .px(px(8.))
                        .py(px(3.))
                        .border_t_1()
                        .border_color(theme.border)
                        .bg(theme.surface)
                        .text_color(theme.danger)
                        .text_size(tokens::font::caption())
                        .whitespace_normal()
                        .child(message),
                )
            })
            .child(status_bar)
    }
}
