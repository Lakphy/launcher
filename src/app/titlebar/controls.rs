//! Session title bar controls. The info popover contains only session identifiers.
use super::*;

const OPEN_IN_MENU_ID: &str = "open-in-app";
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
        let open_in = self.render_open_in_control(workspace_path, cx);
        div()
            .id("header-environment-controls")
            .tab_group()
            .tab_stop(false)
            .flex_none()
            .flex()
            .items_center()
            .gap(px(8.0))
            .children(git_status)
            .children(open_in)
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
            .when(handle.is_open(), |style| style.bg(theme.overlay_strong))
            .tooltip(Tooltip::text(tr!("environment.session_info")));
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

    /// Resolve the "open project in app" targets once, off-thread; the header
    /// control and its menu render purely from the stored list.
    pub(in crate::app) fn detect_open_in_apps(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let apps = cx
                .background_executor()
                .spawn(async move { crate::platform::detect_open_in_apps() })
                .await;
            if apps.is_empty() {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                this.open_in_apps = Rc::new(apps);
                cx.notify();
            });
        })
        .detach();
    }

    /// The app the primary "open in" button targets: the persisted choice
    /// while it is still installed, otherwise the file manager.
    fn preferred_open_in_app(&self) -> Option<&crate::platform::ExternalApp> {
        self.state
            .open_in_app
            .as_deref()
            .and_then(|id| self.open_in_apps.iter().find(|app| app.id == id))
            .or_else(|| self.open_in_apps.iter().find(|app| app.id == "finder"))
            .or_else(|| self.open_in_apps.first())
    }

    /// Open the workspace folder in the catalog app `app_id` and remember it
    /// as the preferred target. Launch Services delivers the open
    /// asynchronously, so this one-shot action never blocks a frame.
    fn open_workspace_in_app(&mut self, path: &Path, app_id: &str, cx: &mut Context<Self>) {
        let Some(bundle_id) = self
            .open_in_apps
            .iter()
            .find(|app| app.id == app_id)
            .map(|app| app.bundle_id)
        else {
            return;
        };
        crate::platform::open_path_in_app(path, bundle_id);
        if self.state.open_in_app.as_deref() != Some(app_id) {
            self.state.open_in_app = Some(app_id.to_owned());
            self.save();
            cx.notify();
        }
    }

    /// The split "open project in app" control: an icon button launching the
    /// preferred app, and a chevron opening the menu of every installed
    /// target. Hidden while there is no local folder to open or app detection
    /// has not landed yet.
    fn render_open_in_control(
        &self,
        workspace_path: Option<&Path>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.daemon.is_remote() {
            return None;
        }
        let path: Rc<Path> = Rc::from(workspace_path?);
        let preferred = self.preferred_open_in_app()?;
        let preferred_id = preferred.id;
        let preferred_label = preferred.label;
        let preferred_icon = preferred.icon.clone();
        let apps = self.open_in_apps.clone();
        let theme = Theme::current(cx);
        let handle = self.menu_handle(OPEN_IN_MENU_ID, cx);
        let focus = self.transcript_control_focus("header-open-in", cx);

        let primary_path = path.clone();
        let key_path = path.clone();
        let primary = div()
            .id("header-open-in")
            .track_focus(&focus)
            .tab_index(0)
            .h_full()
            .px(px(6.0))
            .rounded_tl(tokens::radius::sm())
            .rounded_bl(tokens::radius::sm())
            .border_1()
            .border_color(gpui::transparent_black())
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .focus_visible(|style| style.bg(theme.overlay).border_color(theme.accent))
            .hover(|style| style.bg(theme.overlay))
            .active(|style| style.bg(theme.overlay_strong))
            .tooltip(Tooltip::text(tr!("open_in.open", app = preferred_label)))
            .child(img(preferred_icon).size(px(16.0)).flex_none())
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.open_workspace_in_app(&primary_path, preferred_id, cx);
            }))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    this.open_workspace_in_app(&key_path, preferred_id, cx);
                    cx.stop_propagation();
                }
            }));

        let caret = div()
            .id("header-open-in-caret")
            .h_full()
            .w(tokens::size::control_xs())
            .rounded_tr(tokens::radius::sm())
            .rounded_br(tokens::radius::sm())
            .border_1()
            .border_color(gpui::transparent_black())
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .focus_visible(|style| style.bg(theme.overlay).border_color(theme.accent))
            .hover(|style| style.bg(theme.overlay))
            .active(|style| style.bg(theme.overlay_strong))
            .when(handle.is_open(), |style| style.bg(theme.overlay_strong))
            .tooltip(Tooltip::text(tr!("open_in.choose")))
            .child(icon("icons/chevron-down.svg", 11.0, theme.text_tertiary));

        let weak = cx.entity().downgrade();
        let menu = dropdown_menu(
            caret,
            "header-open-in-menu",
            &handle,
            MenuAlign::BelowRight,
            move |_| {
                apps.iter()
                    .map(|app| {
                        let weak = weak.clone();
                        let path = path.clone();
                        let app_id = app.id;
                        MenuItem::new(app.label, move |_, cx| {
                            let _ = weak.update(cx, |this, cx| {
                                this.open_workspace_in_app(&path, app_id, cx);
                            });
                        })
                        .image(app.icon.clone())
                        .selected(app.id == preferred_id)
                    })
                    .collect()
            },
        );

        // One outlined group, so the two segments read as a single split
        // button even though only the hovered half fills.
        Some(
            div()
                .h(px(28.0))
                .rounded(tokens::radius::sm())
                .border_1()
                .border_color(theme.border_strong)
                .flex_none()
                .flex()
                .items_center()
                .child(primary)
                .child(div().w(px(1.0)).h_full().flex_none().bg(theme.border))
                .child(menu)
                .into_any_element(),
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
