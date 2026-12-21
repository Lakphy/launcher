//! On-demand, read-only pages. Live controls and their bounded output tail
//! stay in the registry. Each open history tab holds only one list page and
//! one output page, and closing the tab drops both.
use super::*;
use launcher_client::{Command, ResponsePayload, SubagentRecord};

const CONTENT: &str = "subagent-history-content";
const ROW_HEIGHT: f32 = 54.0;

#[derive(Default)]
struct Pages {
    // Server cursors are opaque. In particular UTF-8 output pages need not
    // have the same byte length; keep the exact offsets when going back.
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
}

pub(super) struct History {
    entries: Rc<Vec<Entry>>,
    list: ListState,
    scrollbar: Rc<ScrollbarState>,
    cursor: usize,
    pages: Pages,
    detail: Option<Detail>,
    pending: Option<Uuid>,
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
            error: None,
        }
    }
}

impl History {
    fn request(&mut self, session_id: Uuid) -> (Uuid, Command) {
        let request_id = Uuid::new_v4();
        self.pending = Some(request_id);
        self.error = None;
        let command = if let Some(detail) = &self.detail {
            Command::ReadSubagentOutput {
                session_id,
                id: self.entries[self.cursor].record.id,
                offset: detail.pages.current().unwrap_or_default(),
            }
        } else {
            Command::ListSubagents {
                session_id,
                before: self.pages.current(),
            }
        };
        (request_id, command)
    }

    fn apply(&mut self, request_id: Uuid, result: Result<Page, String>) -> bool {
        if self.pending != Some(request_id) {
            return false;
        }
        self.pending = None;
        match (result, self.detail.as_mut()) {
            (Ok(Page::List(entries, next)), None) => {
                self.pages.next = next;
                self.cursor = 0;
                self.list
                    .reset_with_uniform_height(entries.len(), px(ROW_HEIGHT));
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
        self.error = None;
        self.detail = None;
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
        self.background_work
            .get_mut(&session_id)?
            .history
            .as_deref_mut()
    }

    pub(in crate::app) fn close_subagent_history(&mut self) {
        if let Some(id) = self.state.selected_session
            && let Some(registry) = self.background_work.get_mut(&id)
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
        if self.state.selected_session != Some(id) {
            return;
        }
        self.background_work.entry(id).or_default().history = Some(Box::default());
        self.open_right_panel_surface(RightPanelSurface::SubagentHistory, cx);
        self.load_history(id, window, cx);
    }

    fn load_history(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        let Some(history) = self.history_mut(id) else {
            return;
        };
        let (request_id, command) = history.request(id);
        let daemon = self.daemon.clone();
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
                    && this.state.selected_session == Some(id)
                {
                    cx.notify();
                }
            });
        })
        .detach();
        window.focus(&self.transcript_control_focus(CONTENT, cx), cx);
        cx.notify();
    }

    fn inspect_history_entry(
        &mut self,
        id: Uuid,
        index: usize,
        record_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.selected_session != Some(id) {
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
        if let Some(id) = self.state.selected_session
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
        let Some(id) = self.state.selected_session else {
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
        let Some(id) = self.state.selected_session else {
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
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::current(cx);
        let Some(id) = self.state.selected_session else {
            return div().into_any_element();
        };
        let Some(history) = self
            .background_work
            .get(&id)
            .and_then(|registry| registry.history.as_deref())
        else {
            return div().into_any_element();
        };
        let focus = self.transcript_control_focus(CONTENT, cx);
        let detail = history.detail.as_ref();
        let pages = detail.map_or(&history.pages, |detail| &detail.pages);
        let mut toolbar = div()
            .w_full()
            .h(sp(40.0))
            .px(px(8.0))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(6.0))
            .border_b_1()
            .border_color(theme.border);
        if detail.is_some() {
            toolbar = toolbar.child(
                icon_button("history-back", "icons/arrow-left.svg", theme)
                    .track_focus(&self.transcript_control_focus("history-back", cx))
                    .tab_index(0)
                    .tooltip(Tooltip::text(tr!("background.back_to_history")))
                    .on_activation(cx, Self::history_back),
            );
        }
        toolbar = toolbar
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(tokens::font::subhead())
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.text_secondary)
                    .child(if detail.is_some() {
                        history.entries[history.cursor].date.clone()
                    } else {
                        tr!("background.history")
                    }),
            )
            .child(
                icon_button("history-refresh", "icons/rotate-cw.svg", theme)
                    .track_focus(&self.transcript_control_focus("history-refresh", cx))
                    .tab_index(0)
                    .tooltip(Tooltip::text(tr!("common.refresh")))
                    .on_activation(cx, move |this, window, cx| {
                        this.load_history(id, window, cx)
                    }),
            );
        let body = div()
            .id(CONTENT)
            .flex_1()
            .min_h_0()
            .relative()
            .track_focus(&focus)
            .tab_index(0)
            .tab_stop(true)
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
                                ButtonSize::Md,
                                false,
                                &theme,
                            )
                            .track_focus(&self.transcript_control_focus("history-retry", cx))
                            .child(tr!("common.retry"))
                            .on_activation(cx, move |this, window, cx| {
                                this.load_history(id, window, cx)
                            }),
                        )
                    })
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
                    div()
                        .id(("history-entry", index))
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
                                        .child(single_line_label(&item.title)),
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
            .child(toolbar)
            .child(body);
        if pages.current().is_some() || pages.next.is_some() {
            let mut pager = div()
                .flex_none()
                .min_h(sp(40.0))
                .px(px(8.0))
                .border_t_1()
                .border_color(theme.border)
                .flex()
                .items_center()
                .gap(px(6.0));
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
                    .child(action)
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
