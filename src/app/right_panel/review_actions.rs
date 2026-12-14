//! Review actions keep the identity of the row that was actually painted.
//! A delayed click must not edit the same row number in another checkout.
use super::*;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum FileActionSite {
    Tree,
    Header,
    Sticky,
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
        Some(controls)
    }
}
