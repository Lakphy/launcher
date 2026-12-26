//! Expanded command results are desktop-only. The transcript keeps the
//! daemon's small summary and reference, even after loading the full result.
use super::*;
use launcher_client::{Command, ResponsePayload};

// Bound layout for both a single enormous line and very tall build logs.
const PAGE_BYTES: usize = 8 * 1024;
const PAGE_LINES: usize = 120;

struct Pages {
    full: SharedString,
    ranges: Vec<Range<usize>>,
    index: usize,
    visible: SharedString,
}

impl Pages {
    fn new(text: String) -> Option<Self> {
        if text.is_empty() {
            return None;
        }
        let mut ranges = Vec::new();
        let mut start = 0;
        while start < text.len() {
            let mut end = text.floor_char_boundary(start + PAGE_BYTES);
            // A very long Windows line may span pages. Move the entire
            // newline to the next page rather than displaying a stray CR.
            if text.as_bytes().get(end) == Some(&b'\n') && text.as_bytes()[end - 1] == b'\r' {
                end -= 1;
            }
            let slice = &text[start..end];
            let mut lines = slice.match_indices('\n');
            let next = if let Some((offset, _)) = lines.nth(PAGE_LINES - 1) {
                start + offset + 1
            } else if end < text.len() {
                slice.rfind('\n').map_or(end, |offset| start + offset + 1)
            } else {
                end
            };
            ranges.push(start..next);
            start = next;
        }
        let full = SharedString::from(text);
        let visible = if ranges.len() == 1 {
            full.clone()
        } else {
            SharedString::from(full[ranges[0].clone()].to_owned())
        };
        Some(Self {
            full,
            ranges,
            index: 0,
            visible,
        })
    }

    fn select(&mut self, page: usize) -> bool {
        let Some(range) = self.ranges.get(page) else {
            return false;
        };
        if self.index == page {
            return false;
        }
        self.visible = SharedString::from(self.full[range.clone()].to_owned());
        self.index = page;
        true
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Request {
    session: Uuid,
    activity: Uuid,
    output: Uuid,
    generation: u64,
}

struct Entry {
    request: Request,
    loading: bool,
    pages: Option<Pages>,
}

#[derive(Default)]
pub(super) struct Cache {
    entries: HashMap<Uuid, Entry>,
    generation: u64,
}

impl Cache {
    pub(super) fn clear(&mut self) {
        self.entries.clear();
    }

    pub(super) fn remove(&mut self, activity: Uuid) {
        self.entries.remove(&activity);
    }

    fn begin(
        &mut self,
        session: Uuid,
        activity: Uuid,
        output: Option<Uuid>,
        expanded: bool,
    ) -> Option<Request> {
        let Some(output) = output.filter(|_| expanded) else {
            self.remove(activity);
            return None;
        };
        if self
            .entries
            .get(&activity)
            .is_some_and(|e| e.request.session == session && e.request.output == output)
        {
            return None;
        }
        self.generation = self.generation.wrapping_add(1);
        let request = Request {
            session,
            activity,
            output,
            generation: self.generation,
        };
        self.entries.insert(
            activity,
            Entry {
                request,
                loading: true,
                pages: None,
            },
        );
        Some(request)
    }

    fn finish(&mut self, current: Option<Uuid>, request: Request, pages: Option<Pages>) -> bool {
        let Some(entry) = self.entries.get_mut(&request.activity) else {
            return false;
        };
        if current != Some(request.session) || entry.request != request || !entry.loading {
            return false;
        }
        entry.loading = false;
        entry.pages = pages;
        true
    }

    /// Both strings share their backing storage across frames. Copying the
    /// whole output is reserved for an explicit clipboard action.
    pub(super) fn content(&self, activity: &ActivityItem) -> Option<(SharedString, SharedString)> {
        let entry = self.entries.get(&activity.id)?;
        if activity.output_ref != Some(entry.request.output) {
            return None;
        }
        let pages = entry.pages.as_ref()?;
        Some((pages.visible.clone(), pages.full.clone()))
    }
}

impl Launcher {
    pub(super) fn refresh_tool_output(&mut self, id: Uuid, block: usize, cx: &mut Context<Self>) {
        let Some(session) = self.server.state.selected_session else {
            return;
        };
        let expanded = self.expanded_activity_items.get(&id) == Some(&true);
        let output = if expanded {
            self.selected_transcript_blocks()
                .get(block)
                .and_then(|b| b.activities.iter().find(|a| a.id == id && a.complete))
                .and_then(|a| a.output_ref)
        } else {
            None
        };
        let Some(request) = self.tool_outputs.begin(session, id, output, expanded) else {
            return;
        };
        let daemon = self.server.daemon.clone();
        cx.spawn(async move |this, cx| {
            let pages = cx
                .background_executor()
                .spawn(async move {
                    let command = Command::ReadToolOutput {
                        session_id: session,
                        output_id: request.output,
                    };
                    let Ok(ResponsePayload::ToolOutput {
                        output: Some(output),
                    }) = daemon.client().request(session, Uuid::nil(), command)
                    else {
                        return None;
                    };
                    Pages::new(output)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this
                    .tool_outputs
                    .finish(this.server.state.selected_session, request, pages)
                {
                    this.activity_scroll_viewports.borrow_mut().remove(&id);
                    this.remeasure_transcript_block(block);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn render_tool_output_controls(
        &self,
        activity: &ActivityItem,
        block: usize,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let id = activity.id;
        let entry = self.tool_outputs.entries.get(&id)?;
        if activity.output_ref != Some(entry.request.output) {
            return None;
        }
        let row = div()
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(tokens::space::sm())
            .text_size(tokens::font::subhead())
            .text_color(theme.text_secondary);
        if entry.loading {
            return Some(row.child(tr!("common.loading")));
        }
        let control = |name: &str, label: String, disabled: bool, cx: &mut Context<Self>| {
            let key = format!("tool-output-{name}-{id}");
            let focus = self.transcript_control_focus(key.clone(), cx);
            button(
                SharedString::from(key),
                ButtonVariant::Secondary,
                ButtonSize::Sm,
                disabled,
                theme,
            )
            .track_focus(&focus)
            .tab_stop(!disabled)
            .label(label)
        };
        let Some(pages) = entry.pages.as_ref() else {
            let retry = control("retry", tr!("common.retry"), false, cx).on_activation(
                cx,
                move |this, _, cx| {
                    this.tool_outputs.remove(id);
                    this.refresh_tool_output(id, block, cx);
                    cx.notify();
                },
            );
            return Some(row.child(tr!("background.unavailable")).child(retry));
        };
        let total = pages.ranges.len();
        if total <= 1 {
            return None;
        }
        let index = pages.index;
        let page_button = |name, label, target: Option<usize>, cx: &mut Context<Self>| {
            let button = control(name, label, target.is_none(), cx);
            let Some(index) = target else { return button };
            button.on_activation(cx, move |this, _, cx| {
                if let Some(entry) = this.tool_outputs.entries.get_mut(&id)
                    && let Some(pages) = &mut entry.pages
                    && pages.select(index)
                {
                    this.pin_transcript_for_disclosure();
                    this.activity_scroll_viewports.borrow_mut().remove(&id);
                    this.remeasure_transcript_block(block);
                    cx.notify();
                }
            })
        };
        Some(
            row.child(page_button(
                "back",
                tr!("background.previous_page"),
                index.checked_sub(1),
                cx,
            ))
            .child(format!("{} / {total}", index + 1))
            .child(page_button(
                "next",
                tr!("background.next_page"),
                (index + 1 < total).then_some(index + 1),
                cx,
            )),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_command_output_loads_once_only_for_the_current_expansion() {
        let (session, activity, output) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let mut cache = Cache::default();
        assert!(cache.begin(session, activity, None, true).is_none());
        assert!(
            cache
                .begin(session, activity, Some(output), false)
                .is_none()
        );
        let first = cache.begin(session, activity, Some(output), true).unwrap();
        assert!(cache.begin(session, activity, Some(output), true).is_none());
        cache.remove(activity);
        let second = cache.begin(session, activity, Some(output), true).unwrap();
        assert!(!cache.finish(Some(session), first, Pages::new("old".into())));
        assert!(!cache.finish(Some(Uuid::new_v4()), second, Pages::new("other".into())));
        assert!(cache.finish(Some(session), second, Pages::new("new".into())));
        let mut item = ActivityItem::new(None, ActivityKind::Command, "tool", None, true);
        item.id = activity;
        item.output_ref = Some(output);
        item.output = Some("summary".to_owned());
        let (visible, full) = cache.content(&item).unwrap();
        assert_eq!(&*visible, "new");
        assert_eq!(visible, full);
        assert_eq!(item.output.as_deref(), Some("summary"));
        let replacement = cache
            .begin(session, activity, Some(Uuid::new_v4()), true)
            .unwrap();
        assert!(cache.content(&item).is_none());
        cache.clear();
        assert!(!cache.finish(Some(session), replacement, None));
    }

    #[test]
    fn long_windows_lines_keep_their_newline_together_across_pages() {
        let first = "x".repeat(PAGE_BYTES - 1);
        let mut pages = Pages::new(format!("{first}\r\nend")).unwrap();
        assert_eq!(&*pages.visible, first.as_str());
        assert!(pages.select(1));
        assert_eq!(&*pages.visible, "\r\nend");
    }

    #[test]
    fn tool_output_pages_bound_layout_and_preserve_full_unicode_clipboard_text() {
        let text = format!("{}{}end", "界🚀".repeat(100_000), "line\n".repeat(10_000));
        let mut pages = Pages::new(text.clone()).unwrap();
        let mut joined = String::new();
        for i in 0..pages.ranges.len() {
            assert_eq!(pages.select(i), i != 0);
            assert!(pages.visible.len() <= PAGE_BYTES);
            assert!(pages.visible.lines().count() <= PAGE_LINES);
            joined.push_str(&pages.visible);
        }
        assert_eq!(joined, text);
        assert_eq!(&*pages.full, text.as_str());
        assert!(!pages.select(pages.ranges.len()));
    }
}
