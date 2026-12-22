//! The session's work in the right panel overview. Detailed logs stay in their own tabs.
use super::*;

#[derive(Default)]
struct Overview<'a> {
    processes: Vec<&'a BackgroundWorkItem>,
    agents: Vec<&'a BackgroundWorkItem>,
    finished: Vec<&'a BackgroundWorkItem>,
}

// Some providers also register ordinary foreground commands to stream their
// output to the transcript. Keep them there until promoted to background work.
fn in_overview(item: &BackgroundWorkItem) -> bool {
    item.key.kind != BackgroundWorkKind::Process
        || item.background
        || can_stop_work(item)
        // A stop request removes the action, not the row, until it settles.
        || item.status == BackgroundWorkStatus::Stopping
}

impl BackgroundWorkRegistry {
    // The toolbar only needs counts. Avoid building rows or cloning titles when
    // the overview is hidden.
    pub(super) fn overview_counts(&self) -> (usize, usize) {
        self.items
            .values()
            .filter(|item| item.status.is_live() && in_overview(item))
            .fold((0, 0), |(processes, agents), item| {
                if item.key.kind == BackgroundWorkKind::Subagent {
                    (processes, agents + 1)
                } else {
                    (processes + 1, agents)
                }
            })
    }

    fn overview(&self) -> Overview<'_> {
        let mut overview = Overview::default();
        for item in self
            .order
            .iter()
            .rev()
            .filter_map(|key| self.items.get(key))
        {
            if !in_overview(item) {
                continue;
            }
            match (item.key.kind, item.status.is_live()) {
                (BackgroundWorkKind::Subagent, true) => overview.agents.push(item),
                // The runs tab includes these alongside the active agents.
                (BackgroundWorkKind::Subagent, false) => continue,
                (_, true) => overview.processes.push(item),
                (_, false) => overview.finished.push(item),
            }
        }
        overview
    }
}

fn background_work_count_summary(processes: usize, agents: usize) -> String {
    let mut parts = Vec::new();
    if processes > 0 {
        parts.push(if processes == 1 {
            tr!("background.process_count_one")
        } else {
            tr!("background.process_count", count = processes)
        });
    }
    if agents > 0 {
        parts.push(if agents == 1 {
            tr!("background.agent_count_one")
        } else {
            tr!("background.agent_count", count = agents)
        });
    }
    parts.join(" · ")
}

impl Launcher {
    pub(in crate::app) fn background_activity_summary(&self) -> String {
        let Some(registry) = self
            .state
            .selected_session
            .and_then(|id| self.background_work.get(&id))
        else {
            return String::new();
        };
        let (processes, agents) = registry.overview_counts();
        background_work_count_summary(processes, agents)
    }

    pub(in crate::app) fn render_background_overview(&self, cx: &mut Context<Self>) -> Option<Div> {
        let session_id = self.selected_session()?.id;
        let registry = self.background_work.get(&session_id);
        let overview = registry
            .map(BackgroundWorkRegistry::overview)
            .unwrap_or_default();
        let expanded = registry.is_some_and(|registry| registry.finished_expanded);
        let theme = Theme::current(cx);
        let heading = |glyph: &'static str, label: SharedString| {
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
                .child(icon(glyph, 15.0, theme.text_secondary))
                .child(div().min_w_0().truncate().child(label))
        };
        let count = |n: usize| {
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
                .text_color(if n > 0 {
                    theme.text
                } else {
                    theme.text_tertiary
                })
                .child(n.to_string())
        };
        let divider = || div().mx(sp(12.0)).h(px(1.0)).flex_none().bg(theme.border);
        let mut section = div()
            .w_full()
            .flex_none()
            .flex()
            .flex_col()
            .tab_group()
            .tab_stop(false);

        // Keep both live groups visible even before the first event arrives.
        for (kind, label, items) in [
            (
                BackgroundWorkKind::Subagent,
                tr_cow!("background.agents"),
                overview.agents,
            ),
            (
                BackgroundWorkKind::Process,
                tr_cow!("background.processes"),
                overview.processes,
            ),
        ] {
            let agents = kind == BackgroundWorkKind::Subagent;
            section = section
                .when(!agents, |el| el.child(divider()))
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
                            heading(work_kind_icon(kind), label.into()).child(count(items.len())),
                        )
                        // Saved runs outlive the live registry, even when the count is zero.
                        .when(agents, |el| {
                            let id = "open-subagent-history";
                            el.child(
                                button(id, ButtonVariant::Ghost, ButtonSize::Sm, false, &theme)
                                    .track_focus(&self.transcript_control_focus(id, cx))
                                    .tab_stop(true)
                                    .gap(sp(3.0))
                                    .tooltip(Tooltip::text(tr!("background.history")))
                                    .child(tr_cow!("background.more"))
                                    .child(icon(
                                        "icons/chevron-right.svg",
                                        13.0,
                                        theme.text_tertiary,
                                    ))
                                    .on_activation(cx, move |this, window, cx| {
                                        this.open_subagent_history(session_id, window, cx)
                                    }),
                            )
                        }),
                )
                .children(
                    items
                        .into_iter()
                        .map(|item| self.render_work_row(session_id, item, theme, cx)),
                );
        }

        if !overview.finished.is_empty() {
            let glyph = if expanded {
                "icons/chevron-down.svg"
            } else {
                "icons/chevron-right.svg"
            };
            section = section.child(divider()).child(
                self.overview_action("toggle-finished-work", theme, cx)
                    .h(sp(38.0))
                    .child(
                        heading("icons/check.svg", tr_cow!("background.finished").into())
                            .child(count(overview.finished.len())),
                    )
                    .child(icon(glyph, 15.0, theme.text_tertiary))
                    .on_activation(cx, move |this, _, cx| {
                        if let Some(registry) = this.background_work.get_mut(&session_id) {
                            registry.finished_expanded = !registry.finished_expanded;
                            cx.notify();
                        }
                    }),
            );
            if expanded {
                section = section.children(
                    overview
                        .finished
                        .into_iter()
                        .map(|item| self.render_work_row(session_id, item, theme, cx)),
                );
            }
        }
        Some(section)
    }

    fn overview_action(&self, id: &str, theme: Theme, cx: &mut Context<Self>) -> Stateful<Div> {
        div()
            .id(SharedString::from(id.to_owned()))
            .track_focus(&self.transcript_control_focus(id, cx))
            .tab_index(0)
            .tab_stop(true)
            .w_full()
            .h(sp(32.0))
            .flex_none()
            .flex()
            .items_center()
            .gap(sp(8.0))
            .px(sp(12.0))
            .rounded(tokens::radius::sm())
            .border_1()
            .border_color(gpui::transparent_black())
            .text_size(tokens::font::subhead())
            .text_color(theme.text_secondary)
            .cursor_pointer()
            .hover(|style| style.bg(theme.overlay))
            .active(|style| style.bg(theme.overlay_strong))
            .focus_visible(|style| style.border_color(theme.accent).bg(theme.overlay))
    }

    fn render_work_row(
        &self,
        session_id: Uuid,
        item: &BackgroundWorkItem,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let key = item.key.clone();
        let id = format!("overview-work-{:?}-{}", key.kind, key.provider_id);
        let stop = can_stop_work(item).then(|| {
            let stop_key = key.clone();
            let stop_id = format!("{id}-stop");
            icon_button(
                SharedString::from(stop_id.clone()),
                "icons/stop-filled.svg",
                theme,
            )
            .track_focus(&self.transcript_control_focus(stop_id, cx))
            .tab_index(0)
            .tab_stop(true)
            .flex_none()
            .tooltip(Tooltip::text(tr!("background.stop")))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_activation(cx, move |this, _, cx| {
                this.stop_background_work(session_id, stop_key.clone(), cx);
            })
        });
        let title = single_line_label(&item.title);
        self.overview_action(&id, theme, cx)
            .pl(sp(35.0))
            .when(!item.status.is_live(), |el| {
                el.child(icon(
                    work_kind_icon(item.key.kind),
                    14.0,
                    theme.text_tertiary,
                ))
            })
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .text_color(theme.text)
                    .child(title),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(tokens::font::caption())
                    .text_color(work_status_color(item.status, theme))
                    .child(work_status_label(item.status)),
            )
            .children(stop)
            .on_activation(cx, move |this, _, cx| {
                this.open_background_work_surface(session_id, key.clone(), cx);
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overview_and_activity_indicator_track_only_visible_live_work() {
        use BackgroundWorkKind::{Monitor, Process, Subagent};
        use BackgroundWorkStatus::{Completed, Failed, Monitoring, Running, Stopping};
        let mut registry = BackgroundWorkRegistry::default();
        for (kind, id, status, background) in [
            (Process, "foreground", Running, false),
            (Process, "server", Running, true),
            (Monitor, "watch", Monitoring, false),
            (Subagent, "child", Stopping, false),
            (Subagent, "done", Completed, true),
            (Process, "failed", Failed, true),
        ] {
            let mut item = BackgroundWorkItem::new(kind, id, id, status);
            item.background = background;
            registry.upsert(item);
        }
        let overview = registry.overview();
        let names = |rows: &[&BackgroundWorkItem]| {
            rows.iter()
                .map(|item| item.title.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&overview.processes), ["watch", "server"]);
        assert_eq!(names(&overview.agents), ["child"]);
        assert_eq!(names(&overview.finished), ["failed"]);
        assert_eq!(registry.overview_counts(), (2, 1));
        assert!(!registry.finished_expanded);
        assert!(
            registry
                .items
                .contains_key(&BackgroundWorkKey::new(Process, "foreground"))
        );
        registry.mark_live_lost();
        assert_eq!(registry.overview_counts(), (0, 0));
        let overview = registry.overview();
        assert_eq!(names(&overview.finished), ["failed", "watch", "server"]);
        assert!(overview.agents.is_empty() && overview.processes.is_empty());
    }

    #[test]
    fn completed_agents_leave_the_overview_but_remain_available_to_open_tabs() {
        let mut registry = BackgroundWorkRegistry::default();
        let mut agent = BackgroundWorkItem::new(
            BackgroundWorkKind::Subagent,
            "worker",
            "Review",
            BackgroundWorkStatus::Running,
        );
        registry.upsert(agent.clone());
        assert_eq!(registry.overview().agents.len(), 1);
        agent.status = BackgroundWorkStatus::Completed;
        registry.upsert(agent.clone());
        let overview = registry.overview();
        assert!(overview.agents.is_empty());
        assert!(overview.finished.is_empty());
        assert_eq!(registry.overview_counts(), (0, 0));
        assert_eq!(
            registry.items[&agent.key].status,
            BackgroundWorkStatus::Completed
        );
    }

    #[test]
    fn a_promoted_foreground_process_appears_once() {
        let mut registry = BackgroundWorkRegistry::default();
        let mut item = BackgroundWorkItem::new(
            BackgroundWorkKind::Process,
            "task",
            "server",
            BackgroundWorkStatus::Running,
        );
        assert!(registry.overview().processes.is_empty());
        registry.upsert(item.clone());
        assert!(registry.overview().processes.is_empty());
        assert_eq!(registry.overview_counts(), (0, 0));
        item.background = true;
        registry.upsert(item);
        assert_eq!(registry.overview().processes.len(), 1);
        assert_eq!(registry.overview_counts(), (1, 0));
    }

    #[test]
    fn stopping_a_controllable_process_keeps_its_row_and_count_until_settled() {
        let mut registry = BackgroundWorkRegistry::default();
        let mut item = BackgroundWorkItem::new(
            BackgroundWorkKind::Process,
            "dev",
            "dev server",
            BackgroundWorkStatus::Running,
        );
        item.can_stop = true;
        item.control_id = Some("dev-control".into());
        registry.upsert(item.clone());
        assert_eq!(registry.overview_counts(), (1, 0));
        registry.apply(BackgroundWorkEvent::StopRequested(item.key.clone()));
        let overview = registry.overview();
        assert_eq!(overview.processes.len(), 1);
        assert_eq!(overview.processes[0].status, BackgroundWorkStatus::Stopping);
        assert!(!can_stop_work(overview.processes[0]));
        assert_eq!(registry.overview_counts(), (1, 0));
        item.status = BackgroundWorkStatus::Stopped;
        registry.upsert(item);
        assert_eq!(registry.overview_counts(), (0, 0));
        assert!(registry.overview().processes.is_empty());
    }

    #[test]
    fn work_titles_stay_on_one_line() {
        assert_eq!(
            single_line_label("/bin/zsh -lc 'set -euo pipefail\n  for n in one two'"),
            "/bin/zsh -lc 'set -euo pipefail for n in one two'"
        );
    }
}
