//! One virtualized repository selector for the review surface.
use super::*;

pub(super) struct RepositoryPicker {
    list: ListState,
    scrollbar: Rc<ScrollbarState>,
    focus: FocusHandle,
    cursor: Rc<Cell<Option<usize>>>,
}

impl RepositoryPicker {
    pub(super) fn new(cx: &mut Context<Launcher>) -> Self {
        Self {
            list: ListState::new(0, ListAlignment::Top, px(50.0)),
            scrollbar: ScrollbarState::new(),
            focus: cx.focus_handle().tab_stop(true),
            cursor: Rc::new(Cell::new(None)),
        }
    }
}

impl Launcher {
    pub(in crate::app) fn render_review_repository_picker(
        &self,
        root: Option<&Path>,
        width: f32,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let cwd = self
            .selected_workspace_path()
            .or_else(|| self.selected_project().map(|p| p.path.as_path()))?;
        let data = self.server.git.repositories.snapshot(cwd)?.clone();
        if data.rows.is_empty() {
            return None;
        }
        let active = root.map_or_else(
            || data.rows.first().filter(|row| row.depth == 0).map(|_| 0),
            |root| data.index_of(root),
        );
        let theme = Theme::current(cx);
        let title = active
            .map(|i| data.rows[i].label.clone())
            .unwrap_or_else(|| tr!("repositories.choose").into());
        let chip = MenuChip::new("review-repository")
            .icon("icons/folder.svg", theme.text_secondary)
            .label(title)
            .height(px(28.0))
            .max_w(px(width))
            .min_w_0();
        if data.rows.len() == 1 && active.is_some() {
            return Some(chip.caret(false).disabled(true).into_any_element());
        }

        let picker = &self.repository_card.picker;
        let focus = picker.focus.clone();
        let cursor = picker.cursor.clone();
        let handle = self.menu_handle_with("review-repository", cx, move |open, window, _| {
            cursor.set(None);
            if open {
                let focus = focus.clone();
                crate::ui::menu::focus_after_mount(focus, window);
            }
        });
        let chip = chip.selected(handle.is_open());
        let cursor = picker.cursor.clone();
        let focus = picker.focus.clone();
        let list_state = picker.list.clone();
        let scrollbar = picker.scrollbar.clone();
        let server = self.server.key();
        let session = self.server.state.selected_session;
        let weak = cx.entity().downgrade();
        Some(popover(
            chip,
            &handle,
            MenuAlign::BelowLeft,
            move |popup, window, _| {
                let size = data.rows.len();
                let height = sp(44.0).to_pixels(window.rem_size()).ceil();
                let current = cursor.get().unwrap_or(active.unwrap_or(0)).min(size - 1);
                if list_state.item_count() != size || cursor.get().is_none() {
                    list_state.reset_with_uniform_height(size, height);
                    list_state.scroll_to_reveal_item(current);
                }
                cursor.set(Some(current));
                let visible = (f32::from(window.viewport_size().height) * 0.52 / f32::from(height))
                    .floor()
                    .clamp(1.0, 7.0);
                let select = {
                    let data = data.clone();
                    let popup = popup.clone();
                    let weak = weak.clone();
                    Rc::new(move |index: usize, window: &mut Window, cx: &mut App| {
                        let Some(row) = data.rows.get(index) else {
                            return;
                        };
                        popup.close(window, cx);
                        window.focus(popup.trigger_focus(), cx);
                        window.refresh();
                        let _ = weak.update(cx, |this, cx| {
                            if this.server.key() == server
                                && this.server.state.selected_session == session
                                && this.has_review_repository(&row.root)
                            {
                                this.select_review_repository(row.root.clone(), cx);
                            }
                        });
                    })
                };
                let data = data.clone();
                let choose = select.clone();
                let state = list_state.clone();
                let cursor = cursor.clone();
                let rows = list(list_state.clone(), move |index, _, _| {
                    let Some(row) = data.rows.get(index) else {
                        return div().into_any_element();
                    };
                    let choose = choose.clone();
                    let subtitle = row
                        .status
                        .as_ref()
                        .map(|s| s.branch.clone())
                        .unwrap_or_else(|| tr!("repositories.failed"));
                    div()
                        .id(("review-checkout", index))
                        .role(gpui::Role::ListBoxOption)
                        .aria_label(row.label.clone())
                        .aria_selected(active == Some(index))
                        .w_full()
                        .h(height)
                        .flex()
                        .items_center()
                        .gap(sp(8.0))
                        .pl(sp(9.0 + row.depth.min(3) as f32 * 9.0))
                        .pr(sp(9.0))
                        .rounded(tokens::radius::sm())
                        .cursor_pointer()
                        .when(current == index, |el| el.bg(theme.overlay))
                        .hover(|el| el.bg(theme.overlay_strong))
                        .tooltip(Tooltip::text(row.path.clone()))
                        .child(icon("icons/folder.svg", 14.0, theme.text_secondary))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(tokens::font::body())
                                        .line_height(tokens::font::body_line())
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .child(row.label.clone()),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(tokens::font::caption())
                                        .line_height(tokens::font::caption_line())
                                        .text_color(theme.text_tertiary)
                                        .child(subtitle),
                                ),
                        )
                        .when_some(
                            row.status.as_ref().filter(|s| {
                                s.uncommitted > 0
                                    || s.uncommitted_additions > 0
                                    || s.uncommitted_deletions > 0
                            }),
                            |el, s| {
                                el.child(
                                    div()
                                        .flex_none()
                                        .flex()
                                        .items_center()
                                        .gap(sp(3.0))
                                        .text_size(tokens::font::caption())
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(
                                            div()
                                                .text_color(if s.uncommitted_additions > 0 {
                                                    theme.success
                                                } else {
                                                    theme.text_tertiary
                                                })
                                                .child(format!("+{}", s.uncommitted_additions)),
                                        )
                                        .child(
                                            div()
                                                .text_color(if s.uncommitted_deletions > 0 {
                                                    theme.danger
                                                } else {
                                                    theme.text_tertiary
                                                })
                                                .child(format!("-{}", s.uncommitted_deletions)),
                                        ),
                                )
                            },
                        )
                        .when(active == Some(index), |el| {
                            el.child(icon("icons/check.svg", 14.0, theme.text))
                        })
                        .on_click(move |_, window, cx| choose(index, window, cx))
                        .into_any_element()
                });
                div()
                    .id("review-repository-list")
                    .role(gpui::Role::ListBox)
                    .aria_label(tr_cow!("repositories.choose"))
                    .track_focus(&focus)
                    .border_1()
                    .border_color(theme.border_strong)
                    .rounded(tokens::radius::md())
                    .bg(theme.raised)
                    .p(px(5.0))
                    .w(px(314.0))
                    .on_key_down(move |event: &KeyDownEvent, window, cx| {
                        if event.keystroke.modifiers.modified() {
                            return;
                        }
                        let current = cursor.get().unwrap_or(0).min(size - 1);
                        let next = match event.keystroke.key.as_str() {
                            "up" => (current + size - 1) % size,
                            "down" => (current + 1) % size,
                            "home" => 0,
                            "end" => size - 1,
                            "enter" | "space" => {
                                select(current, window, cx);
                                cx.stop_propagation();
                                return;
                            }
                            _ => return,
                        };
                        cursor.set(Some(next));
                        state.scroll_to_reveal_item(next);
                        window.refresh();
                        cx.stop_propagation();
                    })
                    .child(
                        div()
                            .w_full()
                            .relative()
                            .h(height * (size as f32).min(visible))
                            .child(rows.size_full())
                            .child(scrollbar::vertical(&list_state, &scrollbar)),
                    )
                    .into_any_element()
            },
        ))
    }
}
