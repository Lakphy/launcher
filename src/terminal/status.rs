//! Shared daemon terminal controls; the emulators only differ in grid, input,
//! and focus plumbing. Controls target the active subscription.
use super::{
    TerminalView,
    connection::{Action, Status},
};
use crate::theme::Theme;
use crate::ui::{
    ActivationExt,
    button::{ButtonSize, ButtonVariant, button},
    icon, tokens,
};
use gpui::{Context, div, prelude::*, px};

const TERMINAL_STATUS_BAR_HEIGHT: f32 = 26.0;

fn status_icon_button(
    id: &'static str,
    icon_path: &'static str,
    color: gpui::Hsla,
    active: bool,
    _theme: &Theme,
) -> gpui_component::button::Button {
    use gpui_component::Selectable as _;
    use gpui_component::Sizable as _;
    use gpui_component::button::{Button, ButtonVariants as _};

    Button::new(id)
        .ghost()
        .compact()
        .xsmall()
        .selected(active)
        .rounded(tokens::radius::xs())
        .size(px(20.0))
        .p_0()
        .child(icon(icon_path, tokens::size::ICON_XS, color))
}

impl TerminalView {
    pub(super) fn render_status_bar(&mut self, cx: &mut Context<Self>) -> gpui::Div {
        let theme = Theme::current(cx);
        let short_id = &self.target.id.terminal.simple().to_string()[..8];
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
                .label(tr!("terminal.resume_input"))
                .on_activation(cx, |this, window, cx| {
                    this.resume_input();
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
                .tooltip(format!(
                    "{} ({})",
                    tr!("terminal.clear"),
                    crate::platform::primary_shortcut("⌘K", "Ctrl+K")
                ))
                .on_activation(cx, |this, window, cx| {
                    this.clear_screen(cx);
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
                .tooltip(tr!("terminal.restart"))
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
                    .tooltip(tr!("right_panel.terminal_take_control"))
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
                        .toggled(keep_alive)
                        .tooltip(pin_tooltip)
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
                        .tooltip(tr!("web.terminal_terminate"))
                        .on_activation(cx, |this, window, cx| {
                            let terminal_id = this.daemon_terminal_id();
                            let Some(origin) = this.source().cloned() else {
                                return;
                            };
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
                                    let _ = weak.update(cx, |this, cx| {
                                        if this.daemon_terminal_id() == terminal_id
                                            && !origin.is_disconnected()
                                            && this.source().is_some_and(|client| {
                                                origin.same_connection(client)
                                            })
                                        {
                                            this.send(Action::Terminate, cx)
                                        }
                                    });
                                }
                            })
                            .detach();
                        }),
                    );
            }
        }
        status_bar
    }
}
