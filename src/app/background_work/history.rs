//! Current and past runs share one paged, read-only log. Live controls and output
//! stay in the registry. Each open history tab holds only one list page and
//! one output page, and closing the tab drops both.
use super::*;
use launcher_client::{Command, ResponsePayload, SubagentRecord};

const CONTENT: &str = "subagent-history-content";
const ROW_HEIGHT: f32 = 54.0;

#[derive(Default)]
struct Pages {
    // List pages use an exclusive record ID, output pages use UTF-8 byte
    // offsets. Always keep the exact server cursors for navigation.
    starts: Vec<u64>,
    next: Option<u64>,
}

impl Pages {
    fn current(&self) -> Option<u64> {
        self.starts.last().copied()
    }

    fn advance(&mut self, forward: bool) -> bool {
        if forward {
            let Some(next) = self.next.take() else {
                return false;
            };
            self.starts.push(next);
        } else {
            let Some(previous) = self.starts.pop() else {
                return false;
            };
            self.next = Some(previous);
        }
        true
    }
}

#[derive(Clone)]
struct Entry {
    record: SubagentRecord,
    date: String,
}

enum Page {
    List(Vec<Entry>, Option<u64>),
    Output(String, Option<u64>),
}

fn fetch(
    daemon: launcher_client::DaemonSupervisor,
    session_id: Uuid,
    command: Command,
) -> Result<Page, String> {
    let client = daemon.client();
    if !client
        .daemon_info()
        .capabilities
        .iter()
        .any(|cap| cap == "subagentHistory")
    {
        return Err(tr!("background.history_unsupported"));
    }
    match client.request(session_id, Uuid::nil(), command) {
        Ok(ResponsePayload::SubagentHistory {
            entries,
            next_before,
        }) => {
            let entries = entries
                .into_iter()
                .map(|record| {
                    let date = DateTime::from_timestamp_millis(record.item.started_at_ms as i64)
                        .map(|date| {
                            date.with_timezone(&Local)
                                .format("%Y-%m-%d %H:%M")
                                .to_string()
                        })
                        .unwrap_or_default();
                    Entry { record, date }
                })
                .collect();
            Ok(Page::List(entries, next_before))
        }
        Ok(ResponsePayload::SubagentOutput {
            text, next_offset, ..
        }) => Ok(Page::Output(strip_ansi(&text), next_offset)),
        Ok(_) => Err(tr!("background.unavailable")),
        Err(error) => Err(error.to_string()),
    }
}

#[derive(Default)]
struct Detail {
    pages: Pages,
    output: Option<SharedString>,
    viewport: BackgroundOutputViewport,
    selection: TranscriptSelection,
    // While inspecting a live run we only update that row. Catch up with
    // other runs when the user returns to the list.
    refresh_on_back: bool,
}

pub(super) struct History {
    entries: Rc<Vec<Entry>>,
    list: ListState,
    scrollbar: Rc<ScrollbarState>,
    cursor: usize,
    pages: Pages,
    detail: Option<Detail>,
    pending: Option<Uuid>,
    // A background list update must not block navigation or steal focus.
    refreshing: Option<Uuid>,
    pub(super) list_dirty: bool,
    error: Option<String>,
}

impl Default for History {
    fn default() -> Self {
        Self {
            entries: Rc::default(),
            list: ListState::new(0, ListAlignment::Top, px(100.0)),
            scrollbar: Rc::default(),
            cursor: 0,
            pages: Pages::default(),
            detail: None,
            pending: None,
            refreshing: None,
            list_dirty: false,
            error: None,
        }
    }
}

impl History {
    fn request(&mut self, session_id: Uuid) -> (Uuid, Command) {
        let request_id = Uuid::new_v4();
        if self.refreshing.take().is_some() {
            self.list_dirty = true;
        }
        self.pending = Some(request_id);
        self.error = None;
        let command = if let Some(detail) = &self.detail {
            Command::ReadSubagentOutput {
                session_id,
                id: self.entries[self.cursor].record.id,
                offset: detail.pages.current().unwrap_or_default(),
            }
        } else {
            self.list_dirty = false;
            Command::ListSubagents {
                session_id,
                before: self.pages.current(),
            }
        };
        (request_id, command)
    }

    fn refresh_list(&mut self, session_id: Uuid) -> Option<(Uuid, Command)> {
        if !self.list_dirty
            || self.pending.is_some()
            || self.refreshing.is_some()
            || self.error.is_some()
        {
            return None;
        }
        let before = if let Some(detail) = &mut self.detail {
            let record = &self.entries[self.cursor].record;
            if !record.item.status.is_live() {
                return None;
            }
            detail.refresh_on_back = true;
            // ListSubagents returns id < before in descending order. Pin this
            // read to the open run even if it has moved off the first page.
            record.id.checked_add(1)
        } else {
            self.pages.current()
        };
        let request_id = Uuid::new_v4();
        self.list_dirty = false;
        self.refreshing = Some(request_id);
        Some((request_id, Command::ListSubagents { session_id, before }))
    }

    fn apply(&mut self, request_id: Uuid, result: Result<Page, String>) -> bool {
        let refresh = self.refreshing == Some(request_id);
        if refresh {
            self.refreshing = None;
            // A failed background read must not hide the last good page or
            // prevent a retry on the next lifecycle change.
            let Ok(Page::List(_, _)) = &result else {
                return true;
            };
        } else if self.pending == Some(request_id) {
            self.pending = None;
        } else {
            return false;
        }
        match (result, self.detail.as_mut()) {
            (Ok(Page::List(entries, _)), Some(_)) if refresh => {
                let id = self.entries[self.cursor].record.id;
                if let Some(entry) = entries.into_iter().find(|entry| entry.record.id == id) {
                    Rc::make_mut(&mut self.entries)[self.cursor] = entry;
                }
            }
            (Ok(Page::List(entries, next)), None) => {
                self.pages.next = next;
                // Provider ids can be reused. Anchor the cursor and the top
                // visible row to persistent record ids as new runs arrive.
                let position = |index: usize| {
                    let id = self.entries.get(index)?.record.id;
                    entries.iter().position(|entry| entry.record.id == id)
                };
                let mut top = self.list.logical_scroll_top();
                self.cursor = if refresh {
                    position(self.cursor).unwrap_or(0)
                } else {
                    0
                };
                self.list
                    .reset_with_uniform_height(entries.len(), px(ROW_HEIGHT));
                if refresh
                    && top.item_ix > 0
                    && let Some(index) = position(top.item_ix)
                {
                    top.item_ix = index;
                    self.list.scroll_to(top);
                }
                self.entries = Rc::new(entries);
            }
            (Ok(Page::Output(text, next)), Some(detail)) => {
                detail.pages.next = next;
                detail.output = (!text.is_empty()).then(|| text.into());
                detail.viewport = BackgroundOutputViewport::default();
                detail.selection = TranscriptSelection::default();
            }
            (Err(error), _) => self.error = Some(error),
            _ => self.error = Some(tr!("background.unavailable")),
        }
        true
    }

    fn back(&mut self) {
        self.pending = None;
        self.refreshing = None;
        self.error = None;
        self.list_dirty |= self
            .detail
            .take()
            .is_some_and(|detail| detail.refresh_on_back);
    }
}

impl BackgroundWorkRegistry {
    pub(in crate::app) fn history_selected_text(&self) -> Option<String> {
        let history = self.history.as_ref()?;
        if history.pending.is_some() || history.error.is_some() {
            return None;
        }
        history
            .detail
            .as_ref()?
            .selection
            .selection
            .borrow()
            .selected_text()
    }
}

impl Launcher {
    fn history_mut(&mut self, session_id: Uuid) -> Option<&mut History> {
        self.server
            .background_work
            .get_mut(&session_id)?
            .history
            .as_deref_mut()
    }

    pub(in crate::app) fn close_subagent_history(&mut self) {
        if let Some(id) = self.server.state.selected_session
            && let Some(registry) = self.server.background_work.get_mut(&id)
        {
            registry.history = None;
        }
    }

    pub(super) fn open_subagent_history(
        &mut self,
        id: Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.server.state.selected_session != Some(id) {
            return;
        }
        self.server.background_work.entry(id).or_default().history = Some(Box::default());
        self.open_right_panel_surface(RightPanelSurface::SubagentHistory, cx);
        self.load_history(id, window, cx);
    }

    fn load_history(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        let Some(history) = self.history_mut(id) else {
            return;
        };
        let (request_id, command) = history.request(id);
        self.fetch_history_page(id, request_id, command, cx);
        window.focus(&self.transcript_control_focus(CONTENT, cx), cx);
        cx.notify();
    }

    fn fetch_history_page(
        &self,
        id: Uuid,
        request_id: Uuid,
        command: Command,
        cx: &mut Context<Self>,
    ) {
        let daemon = self.server.daemon.clone();
        cx.spawn(async move |this, cx| {
            let page = cx
                .background_executor()
                .spawn(async move { fetch(daemon, id, command) })
                .await;
            let _ = this.update(cx, |this, cx| {
                // Never recreate the tab/session after a close. A background
                // tab can finish loading without changing the visible one.
                if let Some(history) = this.history_mut(id)
                    && history.apply(request_id, page)
                    && this.server.state.selected_session == Some(id)
                {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn inspect_history_entry(
        &mut self,
        id: Uuid,
        index: usize,
        record_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.server.state.selected_session != Some(id) {
            return;
        }
        let Some(history) = self.history_mut(id) else {
            return;
        };
        if history.pending.is_some()
            || history.detail.is_some()
            || history
                .entries
                .get(index)
                .is_none_or(|entry| entry.record.id != record_id)
        {
            return;
        }
        history.cursor = index;
        history.detail = Some(Detail::default());
        self.load_history(id, window, cx);
    }

    fn history_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.server.state.selected_session
            && let Some(history) = self.history_mut(id)
            && history.detail.is_some()
        {
            history.back();
            window.focus(&self.transcript_control_focus(CONTENT, cx), cx);
            cx.notify();
        } else {
            window.focus(&self.composer_focus(cx), cx);
        }
    }

    fn history_page(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.server.state.selected_session else {
            return;
        };
        let Some(history) = self.history_mut(id) else {
            return;
        };
        let pages = match history.detail.as_mut() {
            Some(detail) => &mut detail.pages,
            None => &mut history.pages,
        };
        if history.pending.is_none() && pages.advance(forward) {
            self.load_history(id, window, cx);
        }
    }

    fn history_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.modifiers.modified() {
            return;
        }
        let Some(id) = self.server.state.selected_session else {
            return;
        };
        let Some(history) = self.history_mut(id) else {
            return;
        };
        let key = event.keystroke.key.as_str();
        match key {
            "escape" => self.history_back(window, cx),
            "left" | "right" => self.history_page(key == "right", window, cx),
            _ if history.pending.is_some() || history.error.is_some() => return,
            _ if let Some(detail) = &history.detail => {
                let scroll = &detail.viewport.scroll_handle;
                let offset = scroll.offset();
                let max = scroll.max_offset().y;
                let page = scroll.bounds().size.height * 0.9;
                let next = match key {
                    "up" => offset.y + px(40.0),
                    "down" => offset.y - px(40.0),
                    "pageup" => offset.y + page,
                    "pagedown" | "space" => offset.y - page,
                    "home" => px(0.0),
                    "end" => -max,
                    _ => return,
                }
                .clamp(-max, px(0.0));
                scroll.set_offset(point(offset.x, next));
                cx.notify();
            }
            _ if !history.entries.is_empty() => {
                let last = history.entries.len() - 1;
                match key {
                    "enter" | "space" => {
                        let index = history.cursor;
                        let record = history.entries[index].record.id;
                        self.inspect_history_entry(id, index, record, window, cx);
                    }
                    "up" | "down" | "home" | "end" => {
                        history.cursor = match key {
                            "up" => history.cursor.saturating_sub(1),
                            "down" => (history.cursor + 1).min(last),
                            "home" => 0,
                            _ => last,
                        };
                        history.list.scroll_to_reveal_item(history.cursor);
                        cx.notify();
                    }
                    _ => return,
                }
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    pub(in crate::app) fn render_subagent_history(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::current(cx);
        let Some(id) = self.server.state.selected_session else {
            return div().into_any_element();
        };
        if self.right_panel_visible
            && self.active_page.is_none()
            && let Some((request_id, command)) =
                self.history_mut(id).and_then(|h| h.refresh_list(id))
        {
            self.fetch_history_page(id, request_id, command, cx);
        }
        let Some(history) = self
            .server
            .background_work
            .get(&id)
            .and_then(|registry| registry.history.as_deref())
        else {
            return div().into_any_element();
        };
        let focus = self.transcript_control_focus(CONTENT, cx);
        let detail = history.detail.as_ref();
        let pages = detail.map_or(&history.pages, |detail| &detail.pages);
        let paginated = pages.current().is_some() || pages.next.is_some();
        // The tab already names this list. Only an open record needs a header.
        let refresh = |cx: &mut Context<Self>| {
            let key = "history-refresh";
            let control = if paginated || detail.is_some() {
                icon_button(key, "icons/rotate-cw.svg", theme).tooltip(tr!("common.refresh"))
            } else {
                button(key, ButtonVariant::Ghost, ButtonSize::Sm, false, &theme)
                    .accessibility_label(tr_cow!("common.refresh"))
                    .child(icon("icons/rotate-cw.svg", 13.0, theme.text_secondary))
                    .child(tr!("common.refresh"))
            };
            control
                .track_focus(&self.transcript_control_focus(key, cx))
                .tab_index(0)
                .on_activation(cx, move |this, window, cx| {
                    if let Some(history) = this.history_mut(id)
                        && history.detail.is_some()
                    {
                        history.list_dirty = true;
                    }
                    this.load_history(id, window, cx)
                })
        };
        let toolbar = detail.map(|_| {
            gpui_component::toolbar::Toolbar::new("history-toolbar")
                .w_full()
                .h(sp(32.0))
                .min_h_0()
                .py_0()
                .px(px(8.0))
                .flex_none()
                .gap(px(6.0))
                .border_b_1()
                .border_color(theme.border)
                .child(
                    icon_button("history-back", "icons/arrow-left.svg", theme)
                        .track_focus(&self.transcript_control_focus("history-back", cx))
                        .tab_index(0)
                        .tooltip(tr!("background.back_to_history"))
                        .on_activation(cx, Self::history_back),
                )
                .content(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(tokens::font::subhead())
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text_secondary)
                        .child(history.entries[history.cursor].date.clone()),
                )
                .child(refresh(cx))
        });
        let empty = detail.is_none() && history.entries.is_empty() && !paginated;
        let body = div()
            .id(CONTENT)
            .flex_1()
            .min_h_0()
            .relative()
            .role(if detail.is_some() {
                gpui::Role::Group
            } else {
                gpui::Role::ListBox
            })
            .aria_label(tr_cow!("background.history"))
            .track_focus(&focus.clone().tab_stop(true))
            .border_1()
            .border_color(gpui::transparent_black())
            .focus_visible(|style| style.border_color(theme.accent))
            .on_key_down(cx.listener(Self::history_key_down));
        let body =
            if history.pending.is_some() || history.error.is_some() || history.entries.is_empty() {
                body.flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(8.0))
                    .p(px(12.0))
                    .text_size(tokens::font::subhead())
                    .text_color(theme.text_secondary)
                    .child(history.error.clone().unwrap_or_else(|| {
                        if history.pending.is_some() {
                            tr!("common.loading")
                        } else {
                            tr!("background.no_history")
                        }
                    }))
                    .when(history.error.is_some(), |el| {
                        el.child(
                            button(
                                "history-retry",
                                ButtonVariant::Secondary,
                                ButtonSize::Sm,
                                false,
                                &theme,
                            )
                            .track_focus(&self.transcript_control_focus("history-retry", cx))
                            .label(tr_cow!("common.retry"))
                            .on_activation(cx, move |this, window, cx| {
                                this.load_history(id, window, cx)
                            }),
                        )
                    })
                    .when(
                        empty && history.pending.is_none() && history.error.is_none(),
                        |el| el.child(refresh(cx)),
                    )
            } else if let Some(detail) = detail {
                // A page has a single scroll viewport. Long prompts, the output,
                // and the last line are all reachable from the keyboard.
                let scroll = &detail.viewport.scroll_handle;
                body.child(
                    div()
                        .id("history-detail")
                        .size_full()
                        .overflow_y_scroll()
                        .track_scroll(scroll)
                        .p(px(12.0))
                        .child(self.render_work_card(
                            &history.entries[history.cursor].record.item,
                            detail.output.clone(),
                            None,
                            detail.selection.clone(),
                            None,
                            cx,
                        )),
                )
                .child(scrollbar::vertical(scroll, &detail.viewport.scrollbar))
            } else {
                let entries = history.entries.clone();
                let cursor = focus.is_focused(window).then_some(history.cursor);
                let weak = cx.entity().downgrade();
                let rows = list(history.list.clone(), move |index, _, _| {
                    let Some(entry) = entries.get(index) else {
                        return div().into_any_element();
                    };
                    let item = &entry.record.item;
                    let record_id = entry.record.id;
                    let weak = weak.clone();
                    let color = work_status_color(item.status, theme);
                    let title = SharedString::from(single_line_label(&item.title));
                    div()
                        .id(("history-entry", index))
                        .role(gpui::Role::ListBoxOption)
                        .aria_label(title.clone())
                        .aria_selected(cursor == Some(index))
                        .h(px(ROW_HEIGHT))
                        .w_full()
                        .px(px(10.0))
                        .rounded(tokens::radius::sm())
                        .border_1()
                        .border_color(if cursor == Some(index) {
                            theme.accent
                        } else {
                            gpui::transparent_black()
                        })
                        .cursor_pointer()
                        .hover(|el| el.bg(theme.overlay))
                        .active(|el| el.bg(theme.overlay_strong))
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(rendered_work_status_icon(item.status, 13.0, color))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(4.0))
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(tokens::font::body())
                                        .text_color(theme.text)
                                        .child(title),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(tokens::font::subhead())
                                        .text_color(theme.text_secondary)
                                        .child(format!(
                                            "{} · {} · {}",
                                            work_status_label(item.status),
                                            entry.date,
                                            work_elapsed(item)
                                        )),
                                ),
                        )
                        .child(icon("icons/chevron-right.svg", 12.0, theme.text_tertiary))
                        .on_click(move |_, window, cx| {
                            let _ = weak.update(cx, |this, cx| {
                                this.inspect_history_entry(id, index, record_id, window, cx)
                            });
                        })
                        .into_any_element()
                });
                body.child(rows.size_full())
                    .child(scrollbar::vertical(&history.list, &history.scrollbar))
            };
        let mut panel = div()
            .id("subagent-history")
            .tab_group()
            .tab_stop(false)
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            // GPUI dispatches the window's Escape binding before KeyDown.
            // Navigating a saved task must never arm Stop on a live turn.
            .on_action(cx.listener(|this, _: &CancelTurn, window, cx| {
                this.history_back(window, cx);
            }))
            .children(toolbar)
            .child(body);
        if paginated || (detail.is_none() && !empty) {
            let mut pager = div()
                .flex_none()
                .min_h(sp(34.0))
                .px(px(8.0))
                .border_t_1()
                .border_color(theme.border)
                .flex()
                .items_center()
                .gap(px(6.0));
            if !paginated {
                return panel
                    .child(pager.justify_end().child(refresh(cx)))
                    .into_any_element();
            }
            for forward in [false, true] {
                let (button_id, action) = match (detail.is_some(), forward) {
                    (true, false) => ("history-previous", tr!("background.previous_page")),
                    (true, true) => ("history-next", tr!("background.next_page")),
                    (false, false) => ("history-previous", tr!("background.later")),
                    (false, true) => ("history-next", tr!("background.earlier")),
                };
                let disabled = history.pending.is_some()
                    || if forward {
                        pages.next.is_none()
                    } else {
                        pages.current().is_none()
                    };
                pager = pager.child(
                    button(
                        button_id,
                        ButtonVariant::Ghost,
                        ButtonSize::Sm,
                        disabled,
                        &theme,
                    )
                    .track_focus(&self.transcript_control_focus(button_id, cx))
                    .tab_stop(!disabled)
                    .label(action)
                    .when(!disabled, |b| {
                        b.on_activation(cx, move |this, window, cx| {
                            this.history_page(forward, window, cx)
                        })
                    }),
                );
                if !forward {
                    pager = pager.child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_center()
                            .text_size(tokens::font::subhead())
                            .text_color(theme.text_secondary)
                            .child(tr!("background.page", number = pages.starts.len() + 1)),
                    );
                }
            }
            if detail.is_none() {
                pager = pager.child(refresh(cx));
            }
            panel = panel.child(pager);
        }
        panel.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: u64) -> Entry {
        Entry {
            date: String::new(),
            record: SubagentRecord {
                id,
                runtime_id: Uuid::new_v4(),
                item: BackgroundWorkItem::new(
                    BackgroundWorkKind::Subagent,
                    "same-provider-id",
                    "Worker",
                    BackgroundWorkStatus::Completed,
                ),
                output_bytes: 80_000,
            },
        }
    }

    #[test]
    fn history_list_and_output_follow_separate_server_cursors() {
        let id = Uuid::new_v4();
        let mut history = History::default();
        let (first, request) = history.request(id);
        assert!(
            matches!(request, Command::ListSubagents { session_id, before: None } if session_id == id)
        );
        let entries = (2..=25).rev().map(entry).collect();
        assert!(history.apply(first, Ok(Page::List(entries, Some(2)))));
        assert!(history.pages.advance(true));
        let (older, request) = history.request(id);
        assert!(matches!(
            request,
            Command::ListSubagents {
                before: Some(2),
                ..
            }
        ));
        assert!(history.apply(older, Ok(Page::List(vec![entry(1)], None))));
        assert_eq!(history.list.item_count(), 1);
        history.detail = Some(Detail::default());
        for (offset, next) in [(0, Some(32_767)), (32_767, Some(65_533)), (65_533, None)] {
            let (page, request) = history.request(id);
            assert!(matches!(request, Command::ReadSubagentOutput {
                session_id, id: 1, offset: start
            } if session_id == id && start == offset));
            assert!(history.apply(page, Ok(Page::Output("结果".into(), next))));
            let detail = history.detail.as_mut().unwrap();
            assert_eq!(detail.output.as_deref(), Some("结果"));
            assert_eq!(detail.pages.advance(true), next.is_some());
        }
        assert!(history.detail.as_mut().unwrap().pages.advance(false));
        assert!(matches!(
            history.request(id).1,
            Command::ReadSubagentOutput { offset: 32_767, .. }
        ));
        history.back();
        assert_eq!(history.pages.current(), Some(2));
        assert!(history.pages.advance(false));
        assert_eq!(history.pages.current(), None);
    }

    #[test]
    fn live_and_finished_runs_share_one_list_and_keep_selection_across_updates() {
        let id = Uuid::new_v4();
        let mut history = History::default();
        let mut running = entry(6);
        running.record.item.status = BackgroundWorkStatus::Running;
        let (initial, _) = history.request(id);
        history.apply(initial, Ok(Page::List(vec![running, entry(5)], None)));
        assert_eq!(history.list.item_count(), 2);
        assert!(history.refresh_list(id).is_none());
        history.list_dirty = true;
        let (update, _) = history.refresh_list(id).unwrap();
        history.list_dirty = true;
        assert!(history.refresh_list(id).is_none());
        history.apply(
            update,
            Ok(Page::List(vec![entry(7), entry(6), entry(5)], None)),
        );
        assert_eq!(history.entries[history.cursor].record.id, 6);
        assert_eq!(
            history.entries[history.cursor].record.item.status,
            BackgroundWorkStatus::Completed
        );
        let (late, _) = history.refresh_list(id).unwrap();
        history.detail = Some(Detail::default());
        let (output, command) = history.request(id);
        assert!(matches!(command, Command::ReadSubagentOutput { id: 6, .. }));
        assert!(!history.apply(late, Ok(Page::List(Vec::new(), None))));
        assert!(history.apply(output, Ok(Page::Output("done".into(), None))));
        assert!(history.refresh_list(id).is_none());
        history.back();
        assert!(history.refresh_list(id).is_some());
    }

    #[test]
    fn a_live_detail_updates_by_record_id_without_replacing_its_output_page() {
        let id = Uuid::new_v4();
        let mut history = History::default();
        let mut running = entry(6);
        running.record.item.status = BackgroundWorkStatus::Running;
        let (list, _) = history.request(id);
        history.apply(list, Ok(Page::List(vec![entry(7), running], Some(6))));
        history.cursor = 1;
        history.detail = Some(Detail::default());
        let (first, _) = history.request(id);
        history.apply(first, Ok(Page::Output("first".into(), Some(32_767))));
        assert!(history.detail.as_mut().unwrap().pages.advance(true));
        let (output, _) = history.request(id);
        history.list_dirty = true;
        assert!(history.refresh_list(id).is_none());
        history.apply(output, Ok(Page::Output("second".into(), Some(65_533))));
        let detail = history.detail.as_ref().unwrap();
        detail.selection.selection.borrow_mut().begin_with_span(
            crate::md::selection::TextKey::new("output", 0),
            "second".into(),
            0..3,
        );
        let viewport = detail.viewport.scrollbar.clone();

        let (update, command) = history.refresh_list(id).unwrap();
        assert!(matches!(command, Command::ListSubagents {
            session_id, before: Some(7)
        } if session_id == id));
        history.apply(update, Ok(Page::List(vec![entry(6), entry(5)], Some(5))));
        assert_eq!(history.entries[0].record.id, 7);
        let record = &history.entries[history.cursor].record;
        assert_eq!(record.id, 6);
        assert_eq!(record.item.status, BackgroundWorkStatus::Completed);
        assert_eq!(history.pages.next, Some(6));
        let detail = history.detail.as_ref().unwrap();
        assert_eq!(detail.pages.current(), Some(32_767));
        assert_eq!(detail.pages.next, Some(65_533));
        assert_eq!(detail.output.as_deref(), Some("second"));
        assert_eq!(
            detail
                .selection
                .selection
                .borrow()
                .selected_text()
                .as_deref(),
            Some("sec")
        );
        assert!(Rc::ptr_eq(&viewport, &detail.viewport.scrollbar));
        assert!(history.refresh_list(id).is_none());
        history.back();
        assert!(matches!(
            history.refresh_list(id).unwrap().1,
            Command::ListSubagents { before: None, .. }
        ));
    }

    #[test]
    fn a_missing_or_late_detail_update_never_replaces_the_list() {
        let id = Uuid::new_v4();
        let mut history = History::default();
        let mut running = entry(6);
        running.record.item.status = BackgroundWorkStatus::Running;
        let (list, _) = history.request(id);
        history.apply(list, Ok(Page::List(vec![running], None)));
        history.detail = Some(Detail::default());
        history.list_dirty = true;
        let (missing, _) = history.refresh_list(id).unwrap();
        history.apply(missing, Ok(Page::List(vec![entry(5)], None)));
        assert_eq!(history.entries[0].record.id, 6);
        assert_eq!(
            history.entries[0].record.item.status,
            BackgroundWorkStatus::Running
        );
        history.list_dirty = true;
        let (late, _) = history.refresh_list(id).unwrap();
        history.back();
        let (current, _) = history.refresh_list(id).unwrap();
        assert!(!history.apply(late, Ok(Page::List(vec![entry(5)], None))));
        assert!(history.apply(current, Ok(Page::List(vec![entry(7), entry(6)], None))));
        assert_eq!(history.entries[0].record.id, 7);
    }

    #[test]
    fn background_failure_preserves_the_list_and_allows_the_next_update() {
        let id = Uuid::new_v4();
        let mut history = History::default();
        let (list, _) = history.request(id);
        history.apply(list, Ok(Page::List(vec![entry(6), entry(5)], Some(5))));
        history.cursor = 1;
        history.list_dirty = true;
        let (refresh, _) = history.refresh_list(id).unwrap();
        assert!(history.apply(refresh, Err("offline".into())));
        assert!(history.error.is_none());
        assert_eq!(history.entries[history.cursor].record.id, 5);
        assert_eq!(history.pages.next, Some(5));
        assert!(history.refresh_list(id).is_none());
        history.list_dirty = true;
        let (next, _) = history.refresh_list(id).unwrap();
        assert!(history.apply(
            next,
            Ok(Page::List(vec![entry(7), entry(6), entry(5)], None))
        ));
        assert_eq!(history.entries[0].record.id, 7);
        assert_eq!(history.entries[history.cursor].record.id, 5);
    }

    #[test]
    fn stale_page_cannot_replace_another_record_with_the_same_provider_id() {
        let id = Uuid::new_v4();
        let mut history = History::default();
        let (list, _) = history.request(id);
        history.apply(list, Ok(Page::List(vec![entry(5), entry(4)], None)));
        history.detail = Some(Detail::default());
        let (old, _) = history.request(id);
        history.back();
        history.cursor = 1;
        history.detail = Some(Detail::default());
        let (new, request) = history.request(id);
        assert!(matches!(request, Command::ReadSubagentOutput { id: 4, .. }));
        assert!(!history.apply(old, Ok(Page::Output("old".into(), Some(3)))));
        assert_eq!(history.pending, Some(new));
        assert!(history.apply(new, Err("offline".into())));
        assert_eq!(history.error.as_deref(), Some("offline"));
        let (retry, _) = history.request(id);
        assert!(history.apply(retry, Ok(Page::Output("new".into(), None))));
        assert!(history.error.is_none());
        assert!(!history.apply(old, Err("late error".into())));
        assert_eq!(history.detail.unwrap().output.unwrap().as_ref(), "new");
    }
}
