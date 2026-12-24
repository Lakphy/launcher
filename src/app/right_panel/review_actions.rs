//! Review actions keep the identity of the row that was actually painted.
//! A delayed click must not edit the same row number in another checkout.
use super::*;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum FileActionSite {
    Tree,
    Header,
    Sticky,
}

fn review_discard_scope(source: ReviewDiffSource) -> Option<launcher_client::DiscardScope> {
    match source {
        ReviewDiffSource::Uncommitted | ReviewDiffSource::Staged => {
            Some(launcher_client::DiscardScope::All)
        }
        ReviewDiffSource::Unstaged => Some(launcher_client::DiscardScope::Unstaged),
        ReviewDiffSource::Committed | ReviewDiffSource::Branch => None,
    }
}

impl Launcher {
    fn review_checkout(&self) -> Option<(&Path, &str)> {
        let target = &self.right_panel_diff_target;
        self.repository_card
            .review_checkout(&target.workspace, target.repository.as_deref())
    }

    fn current_review_action(&self, generation: u64, root: &Path) -> bool {
        self.right_panel_diff_generation == generation
            && self.active_right_panel_surface() == Some(&RightPanelSurface::Diff)
            && self.review_workspace().as_ref() == Some(&self.right_panel_diff_target.workspace)
            && self
                .review_checkout()
                .is_some_and(|(selected, _)| selected == root)
            && !self.repository_busy(root)
    }

    pub(super) fn review_publish_controls(
        &self,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let (root, label) = self.review_checkout()?;
        let generation = self.right_panel_diff_generation;
        let theme = Theme::current(cx);
        let disabled = self.commit_operation.is_some() || self.repository_busy(root);
        let discard_scope = review_discard_scope(self.right_panel_diff_target.source);
        let has_files = self
            .right_panel_diff_snapshot
            .as_ref()
            .is_some_and(|snapshot| !snapshot.files.is_empty());
        let discard_all = discard_scope.filter(|_| has_files).map(|scope| {
            let root = root.to_owned();
            let repo_label = label.to_owned();
            let discard_disabled =
                disabled || self.right_panel_diff_loading || self.right_panel_diff_error.is_some();
            let pending = self.repository_discard_pending(&root);
            let focus = self.transcript_control_focus("review-discard-all", cx);
            let tip = match scope {
                launcher_client::DiscardScope::All => {
                    tr!("repositories.discard_all_tip", repo = label)
                }
                launcher_client::DiscardScope::Unstaged => {
                    tr!("repositories.discard_unstaged_all_tip", repo = label)
                }
            };
            button(
                "review-discard-all",
                ButtonVariant::Destructive,
                ButtonSize::Sm,
                discard_disabled,
                &theme,
            )
            .track_focus(&focus)
            .tab_stop(!discard_disabled)
            .tooltip(Tooltip::text(tip))
            .child(if pending {
                motion::spin(icon(
                    "icons/loader-circle.svg",
                    tokens::size::ICON_SM,
                    theme.text_secondary,
                ))
            } else {
                icon(
                    "icons/rewind.svg",
                    tokens::size::ICON_SM,
                    theme.text_secondary,
                )
                .into_any_element()
            })
            .when(!compact, |el| el.child(tr!("diff.discard_all")))
            .on_activation(cx, move |this, window, cx| {
                if !discard_disabled && this.current_review_action(generation, &root) {
                    this.confirm_discard_repository_changes(
                        this.right_panel_diff_target.workspace.clone(),
                        root.clone(),
                        repo_label.clone(),
                        scope,
                        window,
                        cx,
                    );
                }
            })
        });
        let controls = [
            (
                "review-commit",
                "icons/git-commit-horizontal.svg",
                tr!("commit.commit"),
                tr!("diff.review_commit", repo = label),
                false,
            ),
            (
                "review-push",
                "icons/cloud-upload.svg",
                tr!("commit.push"),
                tr!("diff.review_push", repo = label),
                true,
            ),
        ];
        Some(
            div()
                .flex()
                .items_center()
                .flex_none()
                .gap(px(6.0))
                .children(discard_all)
                .children(
                    controls
                        .into_iter()
                        .map(|(id, glyph, text, tip, push_only)| {
                            let root = root.to_owned();
                            let focus = self.transcript_control_focus(id, cx);
                            let (variant, ink) = if push_only {
                                (ButtonVariant::Secondary, theme.text_secondary)
                            } else {
                                (ButtonVariant::Primary, theme.on_inverse)
                            };
                            button(id, variant, ButtonSize::Sm, disabled, &theme)
                                .track_focus(&focus)
                                .tab_stop(!disabled)
                                .tooltip(Tooltip::text(tip))
                                .child(icon(glyph, 14.0, ink))
                                .when(!compact, |el| el.child(text))
                                .on_activation(cx, move |this, window, cx| {
                                    if !disabled && this.current_review_action(generation, &root) {
                                        this.open_review_commit_dialog(
                                            this.right_panel_diff_target.workspace.clone(),
                                            root.clone(),
                                            push_only,
                                            window,
                                            cx,
                                        );
                                    }
                                })
                        }),
                ),
        )
    }

    pub(super) fn review_file_controls(
        &self,
        index: usize,
        file: &crate::review_diff::File,
        site: FileActionSite,
        labels: bool,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let staging = file.staging;
        if !staging.staged && !staging.unstaged {
            return None;
        }
        let (root, label) = self.review_checkout()?;
        let theme = Theme::current(cx);
        let generation = self.right_panel_diff_generation;
        let disabled = self.right_panel_diff_loading
            || self.right_panel_diff_error.is_some()
            || self.repository_busy(root);
        let mut controls = div().flex().items_center().flex_none().gap(px(2.0));
        for (stage, available) in [(true, staging.unstaged), (false, staging.staged)] {
            if !available {
                continue;
            }
            let id = match (site, stage) {
                (FileActionSite::Tree, true) => "review-tree-stage",
                (FileActionSite::Tree, false) => "review-tree-unstage",
                (FileActionSite::Header, true) => "review-header-stage",
                (FileActionSite::Header, false) => "review-header-unstage",
                (FileActionSite::Sticky, true) => "review-sticky-stage",
                (FileActionSite::Sticky, false) => "review-sticky-unstage",
            };
            let focus = self.transcript_control_focus(format!("{id}-{index}"), cx);
            let root = root.to_path_buf();
            let pending = self.file_action_pending(&root, &file.path, stage);
            let (glyph, tip) = if stage {
                (
                    "icons/plus.svg",
                    tr!("diff.stage_file", path = &file.path, repo = label),
                )
            } else {
                (
                    "icons/minus.svg",
                    tr!("diff.unstage_file", path = &file.path, repo = label),
                )
            };
            let item = button(
                (id, index),
                ButtonVariant::Ghost,
                ButtonSize::Sm,
                disabled,
                &theme,
            )
            .track_focus(&focus)
            .tab_stop(!disabled)
            .when(labels, |el| el.bg(theme.overlay).px(px(7.0)).gap(px(3.0)))
            .when(!labels, |el| el.px_0().w(px(22.0)).h(px(22.0)))
            .tooltip(Tooltip::text(tip))
            .child(if pending {
                motion::spin(icon("icons/loader-circle.svg", 13.0, theme.text_secondary))
            } else {
                icon(glyph, 15.0, theme.text_secondary).into_any_element()
            })
            .when(labels, |el| {
                el.child(if stage {
                    tr!("diff.stage")
                } else {
                    tr!("diff.unstage")
                })
            })
            .on_activation(cx, move |this, window, cx| {
                if disabled
                    || this.right_panel_diff_error.is_some()
                    || !this.current_review_action(generation, &root)
                {
                    return;
                }
                let Some(file) = this
                    .right_panel_diff_snapshot
                    .as_ref()
                    .and_then(|snapshot| snapshot.files.get(index))
                else {
                    return;
                };
                // The control can disappear when moving a file between
                // views. Keep keyboard navigation in the file tree.
                if site == FileActionSite::Tree {
                    this.transcript_control_focus("right-panel-diff-tree", cx)
                        .focus(window, cx);
                }
                this.set_review_file_staged(
                    this.right_panel_diff_target.workspace.clone(),
                    root.clone(),
                    file.path.clone(),
                    stage,
                    cx,
                );
            });
            controls = controls.child(item);
        }
        if let Some(scope) = review_discard_scope(self.right_panel_diff_target.source) {
            let id = match site {
                FileActionSite::Tree => "review-tree-discard",
                FileActionSite::Header => "review-header-discard",
                FileActionSite::Sticky => "review-sticky-discard",
            };
            let focus = self.transcript_control_focus(format!("{id}-{index}"), cx);
            let root = root.to_path_buf();
            let repo_label = label.to_owned();
            let pending = self.file_discard_pending(&root, &file.path);
            let tip = match scope {
                launcher_client::DiscardScope::All => {
                    tr!("diff.discard_file", path = &file.path, repo = label)
                }
                launcher_client::DiscardScope::Unstaged => {
                    tr!(
                        "diff.discard_unstaged_file",
                        path = &file.path,
                        repo = label
                    )
                }
            };
            let discard = button(
                (id, index),
                ButtonVariant::Ghost,
                ButtonSize::Sm,
                disabled,
                &theme,
            )
            .track_focus(&focus)
            .tab_stop(!disabled)
            .when(labels, |el| el.bg(theme.overlay).px(px(7.0)).gap(px(3.0)))
            .when(!labels, |el| el.px_0().w(px(22.0)).h(px(22.0)))
            .when(!disabled, |el| {
                el.hover(|style| {
                    style
                        .bg(theme.danger_soft)
                        .border_color(theme.danger_border())
                        .text_color(theme.danger)
                })
                .active(|style| style.bg(theme.danger_soft))
            })
            .tooltip(Tooltip::text(tip))
            .child(if pending {
                motion::spin(icon(
                    "icons/loader-circle.svg",
                    tokens::size::ICON_SM,
                    theme.text_secondary,
                ))
            } else {
                icon(
                    "icons/rewind.svg",
                    tokens::size::ICON_SM,
                    theme.text_secondary,
                )
                .into_any_element()
            })
            .when(labels, |el| el.child(tr!("diff.discard")))
            .on_activation(cx, move |this, window, cx| {
                if disabled
                    || this.right_panel_diff_error.is_some()
                    || !this.current_review_action(generation, &root)
                {
                    return;
                }
                let Some(file) = this
                    .right_panel_diff_snapshot
                    .as_ref()
                    .and_then(|snapshot| snapshot.files.get(index))
                else {
                    return;
                };
                if site == FileActionSite::Tree {
                    this.transcript_control_focus("right-panel-diff-tree", cx)
                        .focus(window, cx);
                }
                this.confirm_discard_review_file(
                    this.right_panel_diff_target.workspace.clone(),
                    root.clone(),
                    repo_label.clone(),
                    file.path.clone(),
                    scope,
                    window,
                    cx,
                );
            });
            controls = controls.child(discard);
        }
        Some(controls)
    }
}
