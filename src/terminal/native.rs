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
    App, Context, FocusHandle, Focusable, IntoElement, Render, Subscription, Window, canvas, div,
    prelude::*, px,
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
}

impl TerminalView {
    pub fn new(
        cwd: PathBuf,
        terminal_id: Uuid,
        existing: Option<Uuid>,
        daemon: DaemonSupervisor,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            cwd,
            terminal_id,
            existing,
            daemon,
            host: None,
            connection: None,
            focus: cx.focus_handle(),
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
        }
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

    pub fn is_read_only(&self) -> bool {
        matches!(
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
            .push(cx.on_focus(&self.focus, window, |this, _, _| {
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
            host.writer(),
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
            GhosttyEvent::Input(bytes) => {
                // The worker toggles the writer gate synchronously with the
                // byte stream. A live query can precede the GPUI status update.
                self.send(Action::Input(bytes), cx);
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
                    && !self.focus.is_focused(window)
                {
                    window.focus(&self.focus, cx);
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
        if let Some(connection) = &self.connection
            && !connection.send(action)
            && !matches!(self.status, Status::Exited(_) | Status::Failed)
        {
            self.error = Some(tr!("terminal.transport_failed"));
            cx.notify();
        }
    }
}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for TerminalView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current(cx);
        let label = match self.status {
            Status::Connecting => tr!("terminal.starting"),
            Status::Reconnecting => tr!("right_panel.terminal_reconnecting"),
            Status::Failed => tr!("terminal.transport_failed"),
            Status::Exited(None) => tr!("terminal.process_exited"),
            Status::Exited(Some(code)) => format!("{} · {code}", tr!("terminal.process_exited")),
            Status::Connected {
                writable: false, ..
            } => tr!("right_panel.terminal_read_only"),
            Status::Connected { .. } => format!(
                "{} · {}",
                &self.terminal_id.simple().to_string()[..8],
                self.tab_label()
            ),
        };
        let radius = tokens::radius::concentric(tokens::radius::LG, 1.0);
        let mut toolbar = div()
            .h(px(34.0))
            .flex_none()
            .px(px(10.))
            .flex()
            .items_center()
            .gap(px(7.))
            .rounded_t(px(radius))
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.surface)
            .child(icon("icons/terminal.svg", 14., theme.text_secondary))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .text_size(tokens::font::subhead())
                    .text_color(theme.text_secondary)
                    .child(label),
            );
        if matches!(self.status, Status::Connected { writable: true, .. }) {
            toolbar = toolbar.child(
                button(
                    "terminal-clear",
                    ButtonVariant::Ghost,
                    ButtonSize::Sm,
                    false,
                    &theme,
                )
                .track_focus(&self.clear_focus)
                .tab_stop(true)
                .tooltip(Tooltip::text(format!(
                    "{} ({})",
                    tr!("terminal.clear"),
                    crate::platform::primary_shortcut("⌘K", "Ctrl+K")
                )))
                .child(tr!("terminal.clear"))
                .on_activation(cx, |this, window, cx| {
                    if let Some(host) = &this.host {
                        host.clear_screen();
                    }
                    window.focus(&this.focus, cx);
                }),
            );
        }
        if matches!(self.status, Status::Exited(_) | Status::Failed) {
            toolbar = toolbar.child(
                button(
                    "terminal-restart",
                    ButtonVariant::Ghost,
                    ButtonSize::Sm,
                    false,
                    &theme,
                )
                .track_focus(&self.restart_focus)
                .tab_stop(true)
                .child(icon("icons/rotate-cw.svg", 12., theme.text_secondary))
                .child(tr!("terminal.restart"))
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
            let label = if !writable {
                tr!("right_panel.terminal_take_control")
            } else if keep_alive {
                tr!("right_panel.terminal_pinned")
            } else {
                tr!("right_panel.terminal_pin")
            };
            toolbar = toolbar.child(
                button(
                    "terminal-control",
                    ButtonVariant::Ghost,
                    ButtonSize::Sm,
                    false,
                    &theme,
                )
                .track_focus(&self.control_focus)
                .tab_stop(true)
                .tooltip(Tooltip::text(if !writable {
                    label.clone()
                } else if keep_alive {
                    tr!("right_panel.terminal_pinned_hint")
                } else {
                    tr!("right_panel.terminal_pin_hint")
                }))
                .when(writable && keep_alive, |button| {
                    button.child(icon("icons/check.svg", 12., theme.accent))
                })
                .child(label)
                .on_activation(cx, move |this, window, cx| {
                    this.send(
                        if writable {
                            Action::KeepAlive(!keep_alive)
                        } else {
                            Action::TakeControl
                        },
                        cx,
                    );
                    window.focus(&this.focus, cx);
                }),
            );
            if writable {
                toolbar = toolbar.child(
                    button(
                        "terminal-end",
                        ButtonVariant::Ghost,
                        ButtonSize::Sm,
                        false,
                        &theme,
                    )
                    .track_focus(&self.terminate_focus)
                    .tab_stop(true)
                    .text_color(theme.danger)
                    .child(tr!("web.terminal_terminate"))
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
                                let _ =
                                    weak.update(cx, |this, cx| this.send(Action::Terminate, cx));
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
            .rounded(px(radius))
            .bg(theme.terminal)
            .child(toolbar)
            .when_some(note, |div, message| {
                div.child(
                    gpui::div()
                        .w_full()
                        .px(px(10.))
                        .py(px(4.))
                        .bg(theme.surface)
                        .text_color(theme.danger)
                        .text_size(tokens::font::subhead())
                        .whitespace_normal()
                        .child(message),
                )
            })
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
                                    host.sync_bounds(bounds, window.scale_factor());
                                }
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .inset_0(),
                    ),
            )
    }
}
