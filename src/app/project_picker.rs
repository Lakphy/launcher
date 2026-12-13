//! The project picker behind the empty-state headline and the composer's
//! project chip: a filter field over a virtualized project list, with the
//! add-project and no-project actions pinned beneath it so a long list can
//! never push them out of reach.
//!
//! The two triggers never have their panels open together, so they share one
//! filter field, one keyboard cursor and one list. Rows are only ranked while
//! a panel is open; a closed picker costs what any other closed menu does.

use gpui::ElementId;
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Matcher, Utf32Str};

use super::composer::next_picker_highlight;
use super::settings::abbreviate_home_path;
use super::*;

const PROJECT_PICKER_ROW_PADDING: f32 = 14.0;
/// Rows drawn before the list scrolls. Whole rows only: the edge fade is the
/// cue that more follow.
const PROJECT_PICKER_VISIBLE_ROWS: f32 = 6.0;
const PROJECT_PICKER_WIDTH: f32 = 328.0;

/// The two triggers share the same actions, but anchor on different sides.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ProjectPickerSite {
    EmptyState,
    Composer,
}

impl ProjectPickerSite {
    fn menu_id(self) -> &'static str {
        match self {
            Self::EmptyState => "empty-state-project",
            Self::Composer => "workspace-project",
        }
    }

    fn align(self) -> MenuAlign {
        match self {
            Self::EmptyState => MenuAlign::BelowCenter,
            // The composer sits at the bottom of the window.
            Self::Composer => MenuAlign::AboveLeft,
        }
    }
}

struct ProjectPickerEntry {
    id: Uuid,
    name: SharedString,
    path: SharedString,
}

/// A keyboard-reachable target, in drawn order: the filtered project rows,
/// then the two pinned actions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ProjectPickerAction {
    Select(Uuid),
    NewProject,
    NoProject,
}

impl ProjectPickerAction {
    const PINNED: [Self; 2] = [Self::NewProject, Self::NoProject];

    fn at(projects: &[ProjectPickerEntry], index: usize) -> Option<Self> {
        if let Some(project) = projects.get(index) {
            Some(Self::Select(project.id))
        } else {
            Self::PINNED.get(index - projects.len()).copied()
        }
    }
}

impl Launcher {
    /// The menu handle for `site`'s picker. Opening resets the filter and the
    /// keyboard cursor and hands focus to the field; closing returns focus to
    /// the composer, as the branch picker does.
    pub(super) fn project_picker_handle(
        &self,
        site: ProjectPickerSite,
        cx: &mut Context<Self>,
    ) -> ContextMenuHandle {
        let weak = cx.entity().downgrade();
        let search = self.project_search.clone();
        let search_focus = search.read(cx).focus_handle(cx);
        self.menu_handle_with(site.menu_id(), cx, move |open, window, cx| {
            let _ = weak.update(cx, |this, cx| {
                this.project_picker_highlight = None;
                if open {
                    // Forces the next sync to reset the list, which also
                    // scrolls the current project back into view.
                    this.project_picker_row_cache.borrow_mut().clear();
                    search.update(cx, |input, cx| input.clear(cx));
                } else {
                    let focus = this.composer_focus(cx);
                    window.focus(&focus, cx);
                }
                cx.notify();
            });
            if open {
                let search_focus = search_focus.clone();
                window.on_next_frame(move |window, _| {
                    window.on_next_frame(move |window, cx| window.focus(&search_focus, cx));
                });
            }
        })
    }

    pub(super) fn render_project_picker<E>(
        &self,
        trigger: E,
        handle: &ContextMenuHandle,
        site: ProjectPickerSite,
        cx: &mut Context<Self>,
    ) -> AnyElement
    where
        E: ParentElement + Styled + InteractiveElement + IntoElement + 'static,
    {
        // The popover never renders its content while closed. Both triggers
        // live on the blank page, so skip building even an empty result set.
        if !handle.is_open() {
            return popover(trigger, handle, site.align(), |_, _, _| {
                div().into_any_element()
            });
        }
        let theme = Theme::current(cx);
        let selected_project = self.state.selected_project;
        let projectless_selected = self.selected_project().is_some_and(Project::is_projectless);
        let projects = Rc::new(visible_project_entries(
            &self.state.projects,
            selected_project,
            self.project_search.read(cx).content(),
            &mut self.project_picker_matcher.borrow_mut(),
            self.home_directory.as_deref(),
        ));
        let action_count = projects.len() + ProjectPickerAction::PINNED.len();
        let rem = px(launcher_client::persistence::sanitized_ui_font_size(
            self.state.ui_font_size,
        ));
        let row_height = (tokens::font::body_line().to_pixels(rem)
            + tokens::font::caption_line().to_pixels(rem))
        .ceil()
            + px(PROJECT_PICKER_ROW_PADDING);
        self.sync_project_picker_rows(&projects, row_height);
        let highlight = self
            .project_picker_highlight
            .filter(|index| *index < action_count);
        let weak = cx.entity().downgrade();
        let search = self.project_search.clone();
        let list_state = self.project_picker_list_state.clone();
        let scrollbar_state = self.project_picker_scrollbar.clone();

        popover(
            trigger,
            handle,
            site.align(),
            move |popover, window, _cx| {
                let rows = if projects.is_empty() {
                    div()
                        .h(px(64.0))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(tokens::font::subhead())
                        .text_color(theme.text_tertiary)
                        .child(tr!("project.none_found"))
                        .into_any_element()
                } else {
                    let list_projects = projects.clone();
                    let list_weak = weak.clone();
                    let list_popover = popover.clone();
                    // Leave room for the filter and pinned actions, even in
                    // a short window with the trigger near its midpoint.
                    let viewport = f32::from(window.viewport_size().height);
                    let available = match site {
                        ProjectPickerSite::EmptyState => viewport / 2.0,
                        ProjectPickerSite::Composer => viewport - tokens::size::CONTROL_LG,
                    } - 144.0;
                    let visible = (available / f32::from(row_height))
                        .floor()
                        .clamp(1.0, PROJECT_PICKER_VISIBLE_ROWS);
                    let height = row_height * (projects.len() as f32).min(visible);
                    div()
                        .id("project-picker-list")
                        .relative()
                        .w_full()
                        .h(height)
                        .flex_none()
                        .px(px(6.0))
                        .child(
                            list(list_state.clone(), move |index, _window, _cx| {
                                let Some(project) = list_projects.get(index) else {
                                    return div().into_any_element();
                                };
                                let project_id = project.id;
                                let selected = selected_project == Some(project_id);
                                let select_weak = list_weak.clone();
                                let select_popover = list_popover.clone();
                                project_picker_row(
                                    ("project-row", index),
                                    highlight == Some(index),
                                    selected,
                                    &theme,
                                )
                                .w_full()
                                .h(row_height)
                                .tooltip(Tooltip::text(project.path.clone()))
                                .child(icon(
                                    if selected {
                                        "icons/folder-open.svg"
                                    } else {
                                        "icons/folder.svg"
                                    },
                                    tokens::size::ICON_LG,
                                    if selected {
                                        theme.text
                                    } else {
                                        theme.text_secondary
                                    },
                                ))
                                .child(
                                    div()
                                        .min_w_0()
                                        .flex_1()
                                        .flex()
                                        .flex_col()
                                        .child(
                                            div()
                                                .truncate()
                                                .font_weight(FontWeight::MEDIUM)
                                                .child(project.name.clone()),
                                        )
                                        .child(
                                            div()
                                                .truncate()
                                                .text_size(tokens::font::caption())
                                                .line_height(tokens::font::caption_line())
                                                .text_color(theme.text_tertiary)
                                                .child(project.path.clone()),
                                        ),
                                )
                                .when(selected, |element| {
                                    element.child(icon(
                                        "icons/check.svg",
                                        tokens::size::ICON_SM,
                                        theme.text,
                                    ))
                                })
                                .on_click(move |_, window, cx| {
                                    select_popover.close(window, cx);
                                    window.refresh();
                                    let _ = select_weak.update(cx, |this, cx| {
                                        this.apply_project_picker_action(
                                            ProjectPickerAction::Select(project_id),
                                            cx,
                                        );
                                    });
                                })
                                .into_any_element()
                            })
                            .size_full(),
                        )
                        .child(scrollbar::edge_fade(
                            list_state.clone(),
                            scrollbar::FadeEdge::Top,
                            theme.raised,
                        ))
                        .child(scrollbar::edge_fade(
                            list_state.clone(),
                            scrollbar::FadeEdge::Bottom,
                            theme.raised,
                        ))
                        .child(scrollbar::vertical(&list_state, &scrollbar_state))
                        .into_any_element()
                };

                let pinned_row = |action: ProjectPickerAction,
                                  id: &'static str,
                                  icon_path: &'static str,
                                  label: String,
                                  selected: bool| {
                    let weak = weak.clone();
                    let popover = popover.clone();
                    let highlighted = highlight
                        .and_then(|index| ProjectPickerAction::at(&projects, index))
                        == Some(action);
                    project_picker_row(id, highlighted, selected, &theme)
                        .mx(px(6.0))
                        .h(px(tokens::size::ROW_STANDARD))
                        .child(
                            div()
                                .w(sp(tokens::size::ICON_LG))
                                .flex_none()
                                .flex()
                                .justify_center()
                                .child(icon(
                                    icon_path,
                                    tokens::size::ICON_MD,
                                    theme.text_secondary,
                                )),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .text_color(theme.text_secondary)
                                .child(label),
                        )
                        .when(selected, |element| {
                            element.child(icon(
                                "icons/check.svg",
                                tokens::size::ICON_SM,
                                theme.text,
                            ))
                        })
                        .on_click(move |_, window, cx| {
                            popover.close(window, cx);
                            window.refresh();
                            let _ = weak.update(cx, |this, cx| {
                                this.apply_project_picker_action(action, cx);
                            });
                        })
                };

                let navigate = |key: &'static str| {
                    let weak = weak.clone();
                    let row_count = projects.len();
                    move |cx: &mut App| {
                        let _ = weak.update(cx, |this, cx| {
                            this.move_project_picker_highlight(key, action_count, row_count, cx);
                        });
                    }
                };
                let next = navigate("down");
                let previous = navigate("up");
                let next_tab = navigate("down");
                let previous_tab = navigate("up");
                let confirm_weak = weak.clone();
                let confirm_projects = projects.clone();
                let confirm_popover = popover.clone();

                div()
                    .w(px(PROJECT_PICKER_WIDTH))
                    // Reset the headline or footer style inherited from the trigger.
                    .text_size(tokens::font::body())
                    .line_height(tokens::font::body_line())
                    .font_weight(FontWeight::NORMAL)
                    .text_color(theme.text)
                    .rounded(tokens::radius::lg())
                    .overflow_hidden()
                    .border_1()
                    .border_color(theme.border_strong)
                    .bg(theme.raised)
                    .flex()
                    .flex_col()
                    .on_action(move |_: &SelectNextEntry, _, cx| next(cx))
                    .on_action(move |_: &SelectPreviousEntry, _, cx| previous(cx))
                    // Nothing here cycles tabs, so tab steps through the rows
                    // like the command palette's.
                    .on_action(move |_: &SelectNextTab, _, cx| next_tab(cx))
                    .on_action(move |_: &SelectPreviousTab, _, cx| previous_tab(cx))
                    .on_action(move |_: &ConfirmEntry, window, cx| {
                        // Read the live cursor: a keystroke can arrive before
                        // the frame that redraws the last move.
                        let action = confirm_weak
                            .update(cx, |this, _| {
                                ProjectPickerAction::at(
                                    &confirm_projects,
                                    this.project_picker_highlight.unwrap_or(0),
                                )
                            })
                            .ok()
                            .flatten();
                        let Some(action) = action else {
                            return;
                        };
                        // Close before applying: the toggle observer updates
                        // `Launcher`, so it cannot run inside the update below.
                        confirm_popover.close(window, cx);
                        window.refresh();
                        let _ = confirm_weak.update(cx, |this, cx| {
                            this.apply_project_picker_action(action, cx);
                        });
                    })
                    .child(
                        div().p(tokens::space::sm()).flex_none().child(
                            TextField::new("project-picker-search", search.clone())
                                .icon("icons/search.svg", tokens::size::ICON_MD)
                                .w_full(),
                        ),
                    )
                    .child(rows)
                    .child(
                        div()
                            .mx(tokens::space::md())
                            .my(tokens::space::xs())
                            .h(px(1.0))
                            .bg(theme.border),
                    )
                    .child(pinned_row(
                        ProjectPickerAction::NewProject,
                        "project-picker-new",
                        "icons/folder-new.svg",
                        tr!("project.new_project"),
                        false,
                    ))
                    .child(pinned_row(
                        ProjectPickerAction::NoProject,
                        "project-picker-none",
                        "icons/x.svg",
                        tr!("project.no_project"),
                        projectless_selected,
                    ))
                    .child(div().h(px(6.0)))
                    .into_any_element()
            },
        )
    }

    /// Keep the virtualized list's item count in step with the filtered rows.
    /// Rows have one fixed height, so a changed set only needs its count.
    fn sync_project_picker_rows(&self, rows: &[ProjectPickerEntry], row_height: Pixels) {
        let mut cached = self.project_picker_row_cache.borrow_mut();
        if cached.iter().eq(rows.iter().map(|row| &row.id)) {
            return;
        }
        *cached = rows.iter().map(|row| row.id).collect();
        self.project_picker_list_state
            .reset_with_uniform_height(rows.len(), row_height);
    }

    /// Move the drawn selection. The filter field keeps focus throughout, so
    /// typing continues to narrow the list.
    fn move_project_picker_highlight(
        &mut self,
        key: &str,
        action_count: usize,
        row_count: usize,
        cx: &mut Context<Self>,
    ) {
        let current = self
            .project_picker_highlight
            .filter(|index| *index < action_count);
        let Some(next) = next_picker_highlight(current, action_count, key) else {
            return;
        };
        self.project_picker_highlight = Some(next);
        // The pinned actions sit outside the list and are always visible.
        if next < row_count {
            self.project_picker_list_state.scroll_to_reveal_item(next);
        }
        cx.notify();
    }

    fn apply_project_picker_action(&mut self, action: ProjectPickerAction, cx: &mut Context<Self>) {
        match action {
            ProjectPickerAction::Select(project_id) => {
                if self.state.selected_project != Some(project_id) {
                    self.select_project_from_composer(project_id, cx);
                }
            }
            ProjectPickerAction::NewProject => self.add_project(cx),
            ProjectPickerAction::NoProject => {
                if !self.selected_project().is_some_and(Project::is_projectless) {
                    self.create_projectless_session_from_composer(cx);
                }
            }
        }
    }
}

fn project_picker_row(
    id: impl Into<ElementId>,
    highlighted: bool,
    selected: bool,
    theme: &Theme,
) -> Stateful<Div> {
    div()
        .id(id)
        .px(px(10.0))
        .rounded(px(tokens::radius::concentric(tokens::radius::LG, 6.0)))
        .flex()
        .items_center()
        .gap(px(10.0))
        .cursor_pointer()
        .when(selected, |element| element.bg(theme.overlay))
        .when(highlighted, |element| element.bg(theme.overlay_strong))
        .hover(|element| element.bg(theme.overlay_strong))
        .active(|element| element.bg(theme.border_strong))
}

/// The picker's project rows. Without a query that is every real project, the
/// current one first; with one, only fuzzy matches, best first. The matcher
/// has no length penalty, so equal scores fall back to fzf's default
/// tiebreak — the shorter name, which puts an exact name above its longer
/// namesakes — and then to the unfiltered order.
fn visible_project_entries(
    projects: &[Project],
    selected: Option<Uuid>,
    query: &str,
    matcher: &mut Matcher,
    home: Option<&Path>,
) -> Vec<ProjectPickerEntry> {
    let entry = |project: &Project| ProjectPickerEntry {
        id: project.id,
        name: project.name.clone().into(),
        path: abbreviate_home_path(&project.path, home).into(),
    };
    let ordered = projects
        .iter()
        .filter(|project| Some(project.id) == selected)
        .chain(
            projects
                .iter()
                .filter(|project| Some(project.id) != selected),
        )
        .filter(|project| !project.is_projectless());
    let query = query.trim();
    if query.is_empty() {
        return ordered.map(entry).collect();
    }

    let pattern = Pattern::parse(query, CaseMatching::Ignore, Normalization::Smart);
    let mut utf32 = Vec::new();
    let mut scored = ordered
        .filter_map(|project| {
            let score = pattern.score(Utf32Str::new(&project.name, &mut utf32), matcher)?;
            Some((score, project.name.chars().count(), project))
        })
        .collect::<Vec<_>>();
    // Stable, so full ties hold their unfiltered order.
    scored.sort_by(|left, right| right.0.cmp(&left.0).then(left.1.cmp(&right.1)));
    scored
        .into_iter()
        .map(|(_, _, project)| entry(project))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn project(name: &str) -> Project {
        Project::from_path(PathBuf::from("/work").join(name))
    }

    fn names(entries: &[ProjectPickerEntry]) -> Vec<&str> {
        entries.iter().map(|entry| entry.name.as_ref()).collect()
    }

    #[test]
    fn project_picker_lists_the_current_project_first() {
        let projects = vec![project("before.town"), project("wikis"), project("crow")];
        let mut matcher = Matcher::new(nucleo_matcher::Config::DEFAULT);
        let entries =
            visible_project_entries(&projects, Some(projects[1].id), "", &mut matcher, None);
        assert_eq!(names(&entries), vec!["wikis", "before.town", "crow"]);
    }

    #[test]
    fn project_picker_distinguishes_same_named_folders_after_filtering() {
        let projects = [project("personal/app"), project("team/app")];
        let mut matcher = Matcher::new(nucleo_matcher::Config::DEFAULT);
        let entries = visible_project_entries(
            &projects,
            Some(projects[1].id),
            "app",
            &mut matcher,
            Some(Path::new("/work")),
        );
        assert_eq!(entries[0].id, projects[1].id);
        assert_eq!(entries[0].path.as_ref(), "~/team/app");
        assert_eq!(entries[1].path.as_ref(), "~/personal/app");
        assert_eq!(
            ProjectPickerAction::at(&entries, 0),
            Some(ProjectPickerAction::Select(projects[1].id))
        );
        assert_eq!(
            ProjectPickerAction::at(&entries, 2),
            Some(ProjectPickerAction::NewProject)
        );
        assert_eq!(
            ProjectPickerAction::at(&entries, 3),
            Some(ProjectPickerAction::NoProject)
        );
        assert_eq!(ProjectPickerAction::at(&entries, 4), None);
    }

    #[test]
    fn project_picker_query_keeps_fuzzy_matches_best_first() {
        let projects = vec![
            project("crow-companion"),
            project("speech-to-subtitle"),
            project("crow"),
            project("launcher-crow-sync"),
        ];
        let mut matcher = Matcher::new(nucleo_matcher::Config::DEFAULT);
        let entries = visible_project_entries(&projects, None, "  CROW ", &mut matcher, None);
        // Every match survives, the exact name ranks above its longer
        // namesakes, and the non-matching project is gone.
        assert_eq!(
            names(&entries),
            vec!["crow", "crow-companion", "launcher-crow-sync"]
        );

        let entries = visible_project_entries(&projects, None, "sts", &mut matcher, None);
        assert_eq!(names(&entries), vec!["speech-to-subtitle"]);

        assert!(visible_project_entries(&projects, None, "zzz", &mut matcher, None).is_empty());
    }

    #[test]
    fn project_picker_ties_keep_the_unfiltered_order() {
        let projects = vec![project("alpha-one"), project("alpha-two")];
        let mut matcher = Matcher::new(nucleo_matcher::Config::DEFAULT);
        // The current project leads ties the same way it leads the full list.
        let entries =
            visible_project_entries(&projects, Some(projects[1].id), "alpha", &mut matcher, None);
        assert_eq!(names(&entries), vec!["alpha-two", "alpha-one"]);
    }
}
