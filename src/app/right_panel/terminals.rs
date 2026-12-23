use super::*;

impl Launcher {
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
