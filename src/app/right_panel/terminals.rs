use super::*;
use launcher_client::{Command, ResponsePayload, TerminalInfo};

impl Launcher {
    /// Only the old and new foreground tab can need a visibility change.
    pub(super) fn sync_terminal_visibility(
        &mut self,
        window: &mut Window,
        covered: bool,
        cx: &mut Context<Self>,
    ) {
        let active = if covered {
            None
        } else if self.active_page == Some(AppPage::Terminal) {
            self.terminal_page.active_tab_id()
        } else if self.active_page.is_none()
            && self.right_panel_visible
            && self.right_panel_slide.is_none()
        {
            self.active_right_panel_surface()
                .and_then(RightPanelSurface::terminal_id)
        } else {
            None
        };
        if active != self.visible_terminal
            && let Some(old) = self.visible_terminal
            && let Some(view) = self.terminal_view_by_id(old).cloned()
        {
            view.update(cx, |view, cx| view.set_visible(false, window, cx));
        }
        self.visible_terminal = active;
        if let Some(id) = active
            && let Some(view) = self.terminal_view_by_id(id).cloned()
        {
            view.update(cx, |view, cx| view.set_visible(true, window, cx));
        }
    }

    fn refresh_terminals(&mut self, cx: &mut Context<Self>) {
        let Some(cwd) = self.selected_workspace_path().map(Path::to_owned) else {
            return;
        };
        if self.terminal_directory.is_loading(&cwd) {
            return;
        }
        self.terminal_directory.invalidate(&cwd);
        let Query::Missing(token) = self.terminal_directory.read(&cwd) else {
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
                if this.terminal_directory.fulfill(token, result) {
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn attach_terminal(&mut self, info: &TerminalInfo, cx: &mut Context<Self>) {
        if self.selected_workspace_path() != Some(info.cwd.as_path()) {
            return;
        }
        let id = info.terminal_id;
        if let Some(index) = self
            .right_panel_surfaces
            .iter()
            .position(|s| s.terminal_id() == Some(id))
        {
            self.select_right_panel_tab(Some(index), cx);
            return;
        }
        // A runtime has one subscription per daemon connection. Do not
        // open the same shell in two tasks on the same desktop.
        if self.has_open_daemon_terminal(id, cx) {
            self.show_toast(tr!("right_panel.terminal_open_elsewhere"));
            return;
        }
        let view = cx.new(|cx| {
            TerminalView::new(
                info.cwd.clone(),
                id,
                Some(info.runtime_id),
                self.daemon.clone(),
                cx,
            )
        });
        self.right_panel_terminals.insert(id, view);
        self.open_right_panel_surface(RightPanelSurface::Terminal(id), cx);
    }

    pub(super) fn render_terminal_directory(&self, cx: &mut Context<Self>) -> Option<Div> {
        let cwd = self.selected_workspace_path()?;
        let theme = Theme::current(cx);
        let path = cwd.to_owned();
        let loading = self.terminal_directory.is_loading(&path);
        let entries = self.terminal_directory.peek(&path);
        let mut section = div()
            .flex()
            .flex_col()
            .w_full()
            .gap(sp(4.))
            .text_size(tokens::font::subhead())
            .text_color(theme.text_secondary)
            .child(
                button(
                    "list-terminals",
                    ButtonVariant::Secondary,
                    ButtonSize::Sm,
                    loading,
                    &theme,
                )
                .track_focus(&self.transcript_control_focus("list-terminals", cx))
                .tab_stop(true)
                .child(if loading {
                    tr!("right_panel.terminal_loading")
                } else if entries.is_some() {
                    tr!("right_panel.terminal_refresh")
                } else {
                    tr!("right_panel.terminal_list")
                })
                .on_activation(cx, |this, _, cx| this.refresh_terminals(cx)),
            );
        if let Some(entries) = entries {
            let items = match entries.as_ref() {
                Err(message) => {
                    return Some(
                        section.child(div().text_color(theme.danger).child(message.clone())),
                    );
                }
                Ok(items) => items,
            };
            if items.is_empty() {
                return Some(section.child(tr!("right_panel.terminal_none")));
            }
            for item in items {
                let item = item.clone();
                let key = format!("attach-terminal-{}", item.terminal_id);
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
                    .track_focus(&focus)
                    .tab_stop(true)
                    .justify_between()
                    .child(format!("{}  ·  {} × {}", &short[..8], item.cols, item.rows))
                    .child(status)
                    .on_activation(cx, move |this, _, cx| this.attach_terminal(&item, cx)),
                );
            }
        }
        Some(section)
    }
}
