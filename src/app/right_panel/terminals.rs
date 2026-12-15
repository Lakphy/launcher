use super::*;

impl Launcher {
    /// Synchronize native Ghostty visibility for every active surface (either
    /// all unzoomed split panes on the Terminal page, or the foreground right
    /// panel terminal on the chat route).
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
