//! The macOS terminal is an AppKit view with a daemon-owned shell. AppKit owns
//! text input and rendering. GPUI owns the toolbar, tab and focus lifecycle.
mod connection;
mod ghostty;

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
use crate::ui::{
    ActivationExt,
    button::{ButtonSize, ButtonVariant, button},
    icon, tokens,
    tooltip::Tooltip,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TerminalViewEvent {
    Focused,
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

    /// Only the foreground surface can stay above the GPUI scene. Hiding it
    /// preserves the native grid and keeps processing the stream off-thread.
    pub fn set_visible(&mut self, visible: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.visible == visible {
            return;
        }
        self.visible = visible;
        if let Some(host) = &self.host {
            if !visible && host.native_focus_within() {
                host.blur();
            }
            host.set_visible(visible);
            if visible && self.focus.is_focused(window) {
                host.focus();
            }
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
        let host = match GhosttyHost::new(window, Theme::current(cx).is_dark, tx) {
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
            .push(cx.on_focus(&self.focus, window, |this, _, cx| {
                cx.emit(TerminalViewEvent::Focused);
                if this.visible
                    && let Some(host) = &this.host
                {
                    host.focus();
                }
            }));
        self.subscriptions
            .push(cx.on_blur(&self.focus, window, |this, window, cx| {
                if window.is_window_active()
                    && window.focused(cx).is_some()
                    && let Some(host) = &this.host
                    && host.native_focus_within()
                {
                    host.blur();
                }
            }));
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
        if self.visible && self.focus.is_focused(window) {
            host.focus();
        }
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
            GhosttyEvent::Focus(focused) => {
                if focused
                    && self.visible
                    && let Some(host) = &self.host
                    && host.native_focus_within()
                {
                    cx.emit(TerminalViewEvent::Focused);
                    if !self.focus.is_focused(window) {
                        window.focus(&self.focus, cx);
                    }
                }
            }
            GhosttyEvent::OpenUrl(value) => {
                if let Ok(url) = url::Url::parse(&value) {
                    match url.scheme() {
                        "http" | "https" | "mailto" => cx.open_url(url.as_str()),
                        "file" if !self.daemon.is_remote() => {
                            if let Ok(path) = url.to_file_path() {
                                crate::platform::reveal_in_file_manager(&path, cx);
                            }
                        }
                        _ => {}
                    }
                }
            }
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

const TERMINAL_STATUS_BAR_HEIGHT: f32 = 26.0;

fn status_icon_button(
    id: &'static str,
    icon_path: &'static str,
    color: gpui::Hsla,
    active: bool,
    theme: &Theme,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .size(px(20.0))
        .flex_none()
        .rounded(tokens::radius::xs())
        .border_1()
        .border_color(if active {
            theme.border
        } else {
            gpui::transparent_black()
        })
        .when(active, |el| el.bg(theme.overlay))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .focus_visible(|style| style.border_color(theme.accent))
        .hover(|el| el.bg(theme.overlay))
        .active(|el| el.bg(theme.overlay_strong))
        .child(icon(icon_path, tokens::size::ICON_XS, color))
}

impl Render for TerminalView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current(cx);
        let short_id = &self.terminal_id.simple().to_string()[..8];
        let (status_color, label) = match self.status {
            Status::Connecting => (theme.text_tertiary, tr!("terminal.starting")),
            Status::Reconnecting => (theme.warning, tr!("right_panel.terminal_reconnecting")),
            Status::Failed => (theme.danger, tr!("terminal.transport_failed")),
            Status::Exited(None) => (theme.text_tertiary, tr!("terminal.process_exited")),
            Status::Exited(Some(code)) => (
                theme.text_tertiary,
                format!("{} · {code}", tr!("terminal.process_exited")),
            ),
            Status::Connected {
                writable: false, ..
            } => (
                theme.warning,
                format!("{short_id} · {}", tr!("right_panel.terminal_read_only")),
            ),
            Status::Connected { .. } => (
                theme.text_tertiary,
                format!("{short_id} · {}", self.tab_label()),
            ),
        };
        let radius = tokens::radius::concentric(tokens::radius::LG, 1.0);
        let corners = self.corners;
        let pane_focused = self.pane_focused_hint;
        let mut status_bar = div()
            .h(px(TERMINAL_STATUS_BAR_HEIGHT))
            .flex_none()
            .px(px(8.))
            .flex()
            .items_center()
            .gap(px(5.))
            .when(corners.bottom_left, |el| el.rounded_bl(px(radius)))
            .when(corners.bottom_right, |el| el.rounded_br(px(radius)))
            .border_t_1()
            .border_color(if pane_focused == Some(true) {
                theme.accent
            } else {
                theme.border
            })
            .bg(theme.surface)
            .when_some(pane_focused, |el, active| {
                el.child(
                    div()
                        .size(px(6.0))
                        .flex_none()
                        .rounded_full()
                        .bg(if active {
                            theme.accent
                        } else {
                            theme.text_ghost
                        }),
                )
            })
            .child(icon(
                "icons/terminal.svg",
                tokens::size::ICON_XS,
                if pane_focused == Some(true) {
                    theme.text_secondary
                } else {
                    status_color
                },
            ))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .text_size(tokens::font::caption())
                    .text_color(status_color)
                    .child(label),
            );
        let writable = matches!(self.status, Status::Connected { writable: true, .. });
        if writable && self.input_paused() {
            status_bar = status_bar.child(
                button(
                    "terminal-resume-input",
                    ButtonVariant::Ghost,
                    ButtonSize::Sm,
                    false,
                    &theme,
                )
                .h(px(20.0))
                .px(px(6.0))
                .text_size(tokens::font::caption())
                .track_focus(&self.clear_focus)
                .tab_index(0)
                .tab_stop(true)
                .child(tr!("terminal.resume_input"))
                .on_activation(cx, |this, window, cx| {
                    if let Some(host) = &this.host {
                        host.input_gate().resume();
                    }
                    this.error = None;
                    window.focus(&this.focus, cx);
                    cx.notify();
                }),
            );
        } else if writable {
            status_bar = status_bar.child(
                status_icon_button(
                    "terminal-clear",
                    "icons/eraser.svg",
                    theme.text_secondary,
                    false,
                    &theme,
                )
                .track_focus(&self.clear_focus)
                .tab_index(0)
                .tab_stop(true)
                .tooltip(Tooltip::text(format!(
                    "{} ({})",
                    tr!("terminal.clear"),
                    crate::platform::primary_shortcut("⌘K", "Ctrl+K")
                )))
                .on_activation(cx, |this, window, cx| {
                    if let Some(host) = &this.host {
                        host.clear_screen();
                    }
                    window.focus(&this.focus, cx);
                }),
            );
        }
        if matches!(self.status, Status::Exited(_) | Status::Failed) {
            status_bar = status_bar.child(
                status_icon_button(
                    "terminal-restart",
                    "icons/rotate-cw.svg",
                    theme.text_secondary,
                    false,
                    &theme,
                )
                .track_focus(&self.restart_focus)
                .tab_index(0)
                .tab_stop(true)
                .tooltip(Tooltip::text(tr!("terminal.restart")))
                .on_activation(cx, |this, window, cx| {
                    this.restart(window, cx);
                }),
            );
        }
        if let Status::Connected {
            writable,
            keep_alive,
            managed: true,
        } = self.status
        {
            if !writable {
                status_bar = status_bar.child(
                    button(
                        "terminal-control",
                        ButtonVariant::Ghost,
                        ButtonSize::Sm,
                        false,
                        &theme,
                    )
                    .h(px(20.0))
                    .px(px(6.0))
                    .text_size(tokens::font::caption())
                    .track_focus(&self.control_focus)
                    .tab_stop(true)
                    .tooltip(Tooltip::text(tr!("right_panel.terminal_take_control")))
                    .child(icon(
                        "icons/lock-open.svg",
                        tokens::size::ICON_XS,
                        theme.text_secondary,
                    ))
                    .child(tr!("right_panel.terminal_take_control"))
                    .on_activation(cx, move |this, window, cx| {
                        this.send(Action::TakeControl, cx);
                        window.focus(&this.focus, cx);
                    }),
                );
            } else {
                let pin_tooltip = if keep_alive {
                    format!(
                        "{} — {}",
                        tr!("right_panel.terminal_pinned"),
                        tr!("right_panel.terminal_pinned_hint")
                    )
                } else {
                    format!(
                        "{} — {}",
                        tr!("right_panel.terminal_pin"),
                        tr!("right_panel.terminal_pin_hint")
                    )
                };
                status_bar = status_bar
                    .child(
                        status_icon_button(
                            "terminal-control",
                            "icons/pin.svg",
                            if keep_alive {
                                theme.accent
                            } else {
                                theme.text_secondary
                            },
                            keep_alive,
                            &theme,
                        )
                        .track_focus(&self.control_focus)
                        .tab_index(0)
                        .tab_stop(true)
                        .tooltip(Tooltip::text(pin_tooltip))
                        .on_activation(cx, move |this, window, cx| {
                            this.send(Action::KeepAlive(!keep_alive), cx);
                            window.focus(&this.focus, cx);
                        }),
                    )
                    .child(
                        status_icon_button(
                            "terminal-end",
                            "icons/power.svg",
                            theme.danger,
                            false,
                            &theme,
                        )
                        .track_focus(&self.terminate_focus)
                        .tab_index(0)
                        .tab_stop(true)
                        .tooltip(Tooltip::text(tr!("web.terminal_terminate")))
                        .on_activation(cx, |_, window, cx| {
                            let decision = window.prompt(
                                gpui::PromptLevel::Warning,
                                &tr!("web.terminal_terminate_confirm"),
                                None,
                                &[
                                    gpui::PromptButton::cancel(tr!("common.cancel")),
                                    gpui::PromptButton::new(tr!("web.terminal_terminate")),
                                ],
                                cx,
                            );
                            cx.spawn(async move |weak, cx| {
                                if decision.await == Ok(1) {
                                    let _ = weak
                                        .update(cx, |this, cx| this.send(Action::Terminate, cx));
                                }
                            })
                            .detach();
                        }),
                    );
            }
        }
        let note = self
            .error
            .clone()
            .or_else(|| self.gap.then(|| tr!("right_panel.terminal_gap")));
        let host = self.host.clone();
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
                    .child(
                        canvas(
                            move |bounds, window, _| {
                                if let Some(host) = &host {
                                    host.set_dark(theme.is_dark);
                                    host.set_top_corners(corners.top_left, corners.top_right);
                                    host.sync_bounds(bounds, window.scale_factor());
                                }
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .inset_0(),
                    ),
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
