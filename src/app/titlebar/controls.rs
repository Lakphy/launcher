//! Session title bar controls. The info popover contains only session identifiers.
use super::*;

const TASK_ID_COPY_CONTROL_ID: &str = "session-info-copy-task-id";
const AGENT_THREAD_ID_COPY_CONTROL_ID: &str = "session-info-copy-agent-thread-id";

#[derive(Clone, Debug, Eq, PartialEq)]
struct TaskIdentifiers {
    task_id: Uuid,
    agent_cli_thread_id: Option<String>,
}

#[derive(Clone)]
struct TaskIdentifierSection {
    values: TaskIdentifiers,
    task_id_copy_focus: FocusHandle,
    agent_cli_thread_id_copy_focus: FocusHandle,
    task_id_copied: bool,
    agent_cli_thread_id_copied: bool,
}

impl From<&AgentSession> for TaskIdentifiers {
    fn from(session: &AgentSession) -> Self {
        Self {
            task_id: session.id,
            agent_cli_thread_id: session.provider_native_id().map(str::to_owned),
        }
    }
}

impl Launcher {
    pub(super) fn render_session_controls(&self, cx: &mut Context<Self>) -> AnyElement {
        let session = self.selected_session();
        let workspace_path = session
            .and_then(|session| self.workspace_path_for_session(session))
            .or_else(|| {
                self.selected_project()
                    .map(|project| project.path.as_path())
            });
        let snapshot = workspace_path.and_then(|path| {
            self.visible_branch_snapshot
                .as_ref()
                .filter(|(snapshot_path, _)| snapshot_path == path)
                .map(|(_, snapshot)| snapshot)
        });
        let change_counts = snapshot
            .map(|snapshot| (snapshot.additions, snapshot.deletions))
            .filter(|(additions, deletions)| *additions > 0 || *deletions > 0);
        let theme = Theme::current(cx);
        let git_status = change_counts.map(|(additions, deletions)| {
            let focus = self.transcript_control_focus("header-git-status", cx);
            div()
                .id("header-git-status")
                .track_focus(&focus)
                .tab_index(0)
                .h(tokens::size::toolbar_button())
                .px(tokens::space::sm())
                .rounded(tokens::radius::sm())
                .border_1()
                .border_color(gpui::transparent_black())
                .flex_none()
                .flex()
                .items_center()
                .gap(px(6.0))
                .cursor_pointer()
                .text_size(tokens::font::subhead())
                .font_weight(FontWeight::MEDIUM)
                .focus_visible(|style| style.bg(theme.overlay).border_color(theme.accent))
                .hover(|style| style.bg(theme.overlay))
                .active(|style| style.bg(theme.overlay_strong))
                .when(additions > 0, |button| {
                    button.child(
                        div()
                            .text_color(theme.success)
                            .child(format!("+{additions}")),
                    )
                })
                .when(deletions > 0, |button| {
                    button.child(
                        div()
                            .text_color(theme.danger)
                            .child(format!("-{deletions}")),
                    )
                })
                .tooltip(Tooltip::text(tr!("environment.changes")))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.set_right_panel_diff_source(ReviewDiffSource::Uncommitted, cx);
                }))
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                        this.set_right_panel_diff_source(ReviewDiffSource::Uncommitted, cx);
                        cx.stop_propagation();
                    }
                }))
                .into_any_element()
        });
        let files = workspace_path.map(|_| {
            toolbar_icon_button("header-workspace-files", "icons/folder.svg", theme)
                .track_focus(&self.transcript_control_focus("header-workspace-files", cx))
                .tab_index(0)
                .tab_stop(true)
                .tooltip(tr!("files.workspace_files"))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_activation(cx, |this, _, cx| {
                    this.open_right_panel_surface(RightPanelSurface::Files, cx);
                })
        });
        div()
            .id("header-environment-controls")
            .tab_group()
            .tab_stop(false)
            .flex_none()
            .flex()
            .items_center()
            .gap(px(8.0))
            .children(git_status)
            .children(files)
            .children(session.map(|session| self.render_session_info(session, cx)))
            .into_any_element()
    }

    fn render_session_info(&self, session: &AgentSession, cx: &mut Context<Self>) -> AnyElement {
        let identifiers = TaskIdentifierSection {
            values: TaskIdentifiers::from(session),
            task_id_copy_focus: self.transcript_control_focus(TASK_ID_COPY_CONTROL_ID, cx),
            agent_cli_thread_id_copy_focus: self
                .transcript_control_focus(AGENT_THREAD_ID_COPY_CONTROL_ID, cx),
            task_id_copied: self.control_was_copied(TASK_ID_COPY_CONTROL_ID),
            agent_cli_thread_id_copied: self.control_was_copied(AGENT_THREAD_ID_COPY_CONTROL_ID),
        };
        let weak = cx.entity().downgrade();
        let theme = Theme::current(cx);
        let handle = self.menu_handle("session-info", cx);
        let trigger = toolbar_icon_button("session-info-trigger", "icons/info.svg", theme)
            .track_focus(handle.trigger_focus())
            .when(handle.is_open(), |style| style.bg(theme.overlay_strong))
            .tooltip(tr!("environment.session_info"));
        popover(
            trigger,
            &handle,
            MenuAlign::BelowRight,
            move |handle, _, cx| {
                let theme = Theme::current(cx);
                div()
                    .id("session-info-card")
                    .track_focus(handle.focus_handle())
                    .w(px(320.0))
                    .p(px(10.0))
                    .rounded(tokens::radius::md())
                    .border_1()
                    .border_color(theme.border_strong)
                    .overflow_hidden()
                    .bg(theme.raised)
                    .child(render_task_identifiers_section(
                        identifiers.clone(),
                        weak.clone(),
                        &theme,
                    ))
                    .into_any_element()
            },
        )
    }
}

fn render_task_identifiers_section(
    section: TaskIdentifierSection,
    weak: WeakEntity<Launcher>,
    theme: &Theme,
) -> Div {
    let mut rows = vec![render_task_identifier_row(
        tr!("environment.task_id"),
        section.values.task_id.to_string(),
        TASK_ID_COPY_CONTROL_ID,
        &section.task_id_copy_focus,
        section.task_id_copied,
        weak.clone(),
        theme,
    )];
    if let Some(thread_id) = section.values.agent_cli_thread_id {
        rows.push(render_task_identifier_row(
            tr!("environment.agent_cli_thread_id"),
            thread_id,
            AGENT_THREAD_ID_COPY_CONTROL_ID,
            &section.agent_cli_thread_id_copy_focus,
            section.agent_cli_thread_id_copied,
            weak,
            theme,
        ));
    }

    div()
        .w_full()
        .tab_group()
        .tab_stop(false)
        .flex()
        .flex_col()
        .gap(px(7.0))
        .children(rows)
}

#[allow(clippy::too_many_arguments)]
fn render_task_identifier_row(
    label: String,
    value: String,
    control_id: &'static str,
    focus: &FocusHandle,
    copied: bool,
    weak: WeakEntity<Launcher>,
    theme: &Theme,
) -> Div {
    let tooltip = Tooltip::text(if copied {
        tr!("common.copied")
    } else {
        tr!("common.copy_named", name = label.clone())
    });
    let copy_value = value.clone();
    let copy_action = Rc::new(move |cx: &mut App| {
        cx.write_to_clipboard(ClipboardItem::new_string(copy_value.clone()));
        let _ = weak.update(cx, |this, cx| {
            this.show_control_copied(control_id, cx);
        });
    });
    let key_copy_action = copy_action.clone();
    let copy_button = div()
        .id(control_id)
        .track_focus(focus)
        .tab_index(0)
        .size(px(24.0))
        .rounded(tokens::radius::sm())
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .focus_visible(|style| {
            style
                .bg(theme.overlay)
                .border_1()
                .border_color(theme.accent)
        })
        .hover(|style| style.bg(theme.overlay_strong))
        .active(|style| style.bg(theme.overlay))
        .tooltip(tooltip)
        .child(icon(
            if copied {
                "icons/check.svg"
            } else {
                "icons/copy.svg"
            },
            12.0,
            theme.text_tertiary,
        ))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, _, cx| {
            copy_action(cx);
            cx.stop_propagation();
        })
        .on_key_down(move |event: &KeyDownEvent, _, cx| {
            if !event.keystroke.modifiers.modified()
                && matches!(event.keystroke.key.as_str(), "enter" | "space")
            {
                key_copy_action(cx);
                cx.stop_propagation();
            }
        });

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(3.0))
        .child(
            div().h(px(20.0)).px(px(8.0)).flex().items_center().child(
                div()
                    .text_size(tokens::font::subhead())
                    .text_color(theme.text_tertiary)
                    .child(label),
            ),
        )
        .child(
            div()
                .w_full()
                .h(px(28.0))
                .pl(px(8.0))
                .rounded(tokens::radius::sm())
                .bg(theme.inset)
                .flex()
                .items_center()
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .text_size(tokens::font::caption())
                        .font_family(md::render::MONO_FAMILY)
                        .text_color(theme.text_secondary)
                        .child(value),
                )
                .child(copy_button),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_session_shows_only_task_id_until_the_provider_supplies_an_id() {
        let mut session = AgentSession::new(Uuid::nil(), ProviderKind::Codex);
        assert_eq!(TaskIdentifiers::from(&session).agent_cli_thread_id, None);
        session.provider_cursor = Some(ProviderResumeCursor::Codex {
            thread_id: "  ".into(),
        });
        assert_eq!(
            TaskIdentifiers::from(&session),
            TaskIdentifiers {
                task_id: session.id,
                agent_cli_thread_id: None
            }
        );
    }

    #[test]
    fn info_popover_uses_launcher_task_and_native_agent_ids() {
        let task_id = Uuid::parse_str("ed28ee51-43cf-4a83-a52f-04c509ca2c09").unwrap();
        let mut session = AgentSession::new(Uuid::nil(), ProviderKind::Codex);
        session.id = task_id;
        session.provider_cursor = Some(ProviderResumeCursor::Codex {
            thread_id: "019cfd7a-6942-78b1-9d47-30576c562321".into(),
        });

        assert_eq!(
            TaskIdentifiers::from(&session),
            TaskIdentifiers {
                task_id,
                agent_cli_thread_id: Some("019cfd7a-6942-78b1-9d47-30576c562321".into()),
            }
        );
    }
}
