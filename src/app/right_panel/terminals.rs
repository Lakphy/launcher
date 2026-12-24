use super::*;

impl Launcher {
    /// Workspace daemon terminals rendered in the right panel overview, using
    /// the same heading/count/row grammar as Subagents and Background processes.
    pub(super) fn render_workspace_terminals_overview(
        &self,
        cwd: &PathBuf,
        has_preceding_section: bool,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        if !self.supports_terminal_v2() {
            return None;
        }
        let theme = Theme::current(cx);
        let loading = self.terminal_page.directory_terminals.is_loading(cwd);
        let snapshot = self.terminal_page.snapshot_directory_terminals(cwd);
        let (items, error) = match snapshot.as_deref() {
            Some(Ok(items)) => (items.as_slice(), None),
            Some(Err(message)) => (&[][..], Some(message.as_str())),
            None => (&[][..], None),
        };
        let count = items.len();
        let refresh_cwd = cwd.to_owned();
        let refresh = icon_button("refresh-workspace-terminals", "icons/rotate-cw.svg", theme)
            .track_focus(&self.transcript_control_focus("refresh-workspace-terminals", cx))
            .tab_index(0)
            .tab_stop(true)
            .flex_none()
            .tooltip(Tooltip::text(tr!("right_panel.terminal_refresh")))
            .when(loading, |el| el.opacity(0.45))
            .on_activation(cx, move |this, _, cx| {
                if !loading {
                    this.refresh_terminal_page_directory(refresh_cwd.clone(), cx);
                }
            });

        let mut section = div()
            .w_full()
            .flex_none()
            .flex()
            .flex_col()
            .tab_group()
            .tab_stop(false)
            .when(has_preceding_section, |el| {
                el.child(div().mx(sp(12.0)).h(px(1.0)).flex_none().bg(theme.border))
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_none()
                    .h(sp(38.0))
                    .pl(sp(13.0))
                    .pr(sp(5.0))
                    .gap(sp(6.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .flex_1()
                            .min_w_0()
                            .gap(sp(8.0))
                            .text_size(tokens::font::subhead())
                            .line_height(tokens::font::subhead_line())
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text_secondary)
                            .child(icon(
                                "icons/terminal.svg",
                                tokens::size::ICON_MD,
                                theme.text_secondary,
                            ))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .child(tr_cow!("right_panel.terminal")),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .h(sp(18.0))
                                    .min_w(sp(18.0))
                                    .px(sp(5.0))
                                    .rounded_full()
                                    .bg(theme.overlay)
                                    .text_size(tokens::font::caption())
                                    .text_color(if count > 0 {
                                        theme.text
                                    } else {
                                        theme.text_tertiary
                                    })
                                    .child(count.to_string()),
                            ),
                    )
                    .child(refresh),
            );

        if let Some(message) = error {
            section = section.child(
                div()
                    .w_full()
                    .pl(sp(35.0))
                    .pr(sp(12.0))
                    .py(sp(4.0))
                    .text_size(tokens::font::caption())
                    .text_color(theme.danger)
                    .child(message.to_owned()),
            );
        }

        for item in items {
            let item = item.clone();
            let id = format!("overview-terminal-{}", item.terminal_id);
            let focus = self.transcript_control_focus(id.clone(), cx);
            let (status, status_color) = if item.exited {
                (tr!("terminal.process_exited"), theme.text_tertiary)
            } else if item.has_writer {
                (tr!("right_panel.terminal_watch"), theme.accent)
            } else {
                (tr!("right_panel.terminal_resume"), theme.accent)
            };
            let short = item.terminal_id.simple().to_string();
            section = section.child(
                div()
                    .id(SharedString::from(id))
                    .track_focus(&focus)
                    .tab_index(0)
                    .tab_stop(true)
                    .w_full()
                    .h(sp(32.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(sp(8.0))
                    .pl(sp(35.0))
                    .pr(sp(12.0))
                    .rounded(tokens::radius::sm())
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .text_size(tokens::font::subhead())
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.overlay))
                    .active(|style| style.bg(theme.overlay_strong))
                    .focus_visible(|style| style.border_color(theme.accent).bg(theme.overlay))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_color(theme.text)
                            .child(format!("{} · {} × {}", &short[..8], item.cols, item.rows)),
                    )
                    .when(item.keep_alive, |el| {
                        el.child(icon(
                            "icons/pin.svg",
                            tokens::size::ICON_XS,
                            theme.text_tertiary,
                        ))
                    })
                    .child(
                        div()
                            .flex_none()
                            .text_size(tokens::font::caption())
                            .text_color(status_color)
                            .child(status),
                    )
                    .on_activation(cx, move |this, _, cx| {
                        this.attach_workspace_terminal(&item, cx);
                    }),
            );
        }

        Some(section)
    }

    pub(in crate::app) fn attach_workspace_terminal(
        &mut self,
        info: &launcher_client::TerminalInfo,
        cx: &mut Context<Self>,
    ) {
        if self.selected_workspace_path() != Some(info.cwd.as_path()) {
            return;
        }
        if let Some(index) = self.right_panel_surfaces.iter().position(|surface| {
            surface
                .terminal_id()
                .and_then(|id| self.right_panel_terminals.get(&id))
                .is_some_and(|view| view.read(cx).daemon_terminal_id() == info.terminal_id)
        }) {
            self.select_right_panel_tab(Some(index), cx);
            return;
        }
        // There can be only one subscription per runtime on this connection.
        if self.has_open_daemon_terminal(info.terminal_id, cx) {
            self.show_toast(tr!("right_panel.terminal_open_elsewhere"));
            return;
        }
        let tab_id = Uuid::new_v4();
        let view = self.build_daemon_terminal(
            info.cwd.clone(),
            info.terminal_id,
            Some(info.runtime_id),
            None,
            cx,
        );
        self.right_panel_terminals.insert(tab_id, view);
        self.open_right_panel_surface(RightPanelSurface::Terminal(tab_id), cx);
    }

    /// Synchronize native Ghostty visibility for every active surface (either
    /// all unzoomed split panes on the Terminal page, or the foreground right
    /// panel terminal on the chat route).
    #[cfg(launcher_ghostty)]
    pub(super) fn sync_terminal_visibility(
        &mut self,
        window: &mut Window,
        covered: bool,
        cx: &mut Context<Self>,
    ) {
        let mut next_visible = HashSet::new();
        if !covered {
            if self.active_page == Some(AppPage::Terminal) {
                self.terminal_page.visible_pane_ids(&mut next_visible);
            } else if self.active_page.is_none()
                && self.right_panel_visible
                && self.right_panel_slide.is_none()
                && let Some(id) = self
                    .active_right_panel_surface()
                    .and_then(RightPanelSurface::terminal_id)
            {
                next_visible.insert(id);
            }
        }
        let to_hide: Vec<Uuid> = self
            .visible_terminals
            .difference(&next_visible)
            .copied()
            .collect();
        for old in to_hide {
            if let Some(view) = self.terminal_view_by_id(old).cloned() {
                view.update(cx, |view, cx| view.set_visible(false, window, cx));
            }
        }
        for &id in &next_visible {
            if let Some(view) = self.terminal_view_by_id(id).cloned() {
                view.update(cx, |view, cx| view.set_visible(true, window, cx));
            }
        }
        self.visible_terminals = next_visible;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::{Query, QueryCache};
    use launcher_client::TerminalInfo;

    #[test]
    fn directory_terminal_snapshot_keeps_previous_list_while_refreshing_same_workspace() {
        let mut cache: QueryCache<PathBuf, Result<Vec<TerminalInfo>, String>> = QueryCache::new(4);
        let workspace_a = PathBuf::from("/workspace/a");
        let workspace_b = PathBuf::from("/workspace/b");
        let info = TerminalInfo {
            terminal_id: Uuid::new_v4(),
            runtime_id: Uuid::new_v4(),
            cwd: workspace_a.clone(),
            cols: 120,
            rows: 36,
            has_writer: false,
            keep_alive: true,
            exited: false,
        };

        let Query::Missing(token) = cache.read(&workspace_a) else {
            panic!("expected initial miss");
        };
        assert!(cache.fulfill(token, Ok(vec![info.clone()])));
        let visible = Some((workspace_a.clone(), cache.peek(&workspace_a).unwrap()));

        // Invalidation starts a refresh, while the previous snapshot stays
        // available for workspace_a and never bleeds into workspace_b.
        cache.invalidate(&workspace_a);
        assert!(cache.peek(&workspace_a).is_none());
        let snapshot_for = |cwd: &PathBuf| {
            cache.peek(cwd).or_else(|| {
                visible
                    .as_ref()
                    .filter(|(path, _)| path == cwd)
                    .map(|(_, result)| Arc::clone(result))
            })
        };
        assert_eq!(
            snapshot_for(&workspace_a)
                .as_deref()
                .and_then(|res| res.as_ref().ok().map(Vec::len)),
            Some(1)
        );
        assert!(snapshot_for(&workspace_b).is_none());
    }
}
