//! Row actions keep the clicked checkout independent of the task's cwd.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RowLayout {
    Full,
    LocalBranch,
    Compact,
    MenuOnly,
}

impl RowLayout {
    pub(super) fn for_width(site: CardSite, width: f32) -> Self {
        if site == CardSite::Overview && width < 320.0 {
            Self::MenuOnly
        } else if width < 394.0 {
            Self::Compact
        } else if width < 480.0 {
            // A repository name and text buttons leave room for the local
            // branch here. The remote is still available in the tooltip.
            Self::LocalBranch
        } else {
            Self::Full
        }
    }

    pub(super) fn compact(self) -> bool {
        matches!(self, Self::Compact | Self::MenuOnly)
    }
}

/// A pinned row can move while its menu is open. Never resolve a click by
/// display index, or infer the workspace checkout from the first visible row.
#[derive(Clone)]
struct RowTarget {
    site: CardSite,
    session: Option<Uuid>,
    workspace: PathBuf,
    root: PathBuf,
    legacy: bool,
}

impl RowTarget {
    fn is_current(&self, app: &Launcher) -> bool {
        let site_active = match self.site {
            CardSite::Greeting => !app.right_panel_visible,
            CardSite::Overview => {
                app.right_panel_visible && app.active_right_panel_surface().is_none()
            }
        };
        app.state.selected_session == self.session
            && site_active
            && app
                .selected_workspace_path()
                .or_else(|| app.selected_project().map(|project| project.path.as_path()))
                == Some(self.workspace.as_path())
            && if self.legacy {
                app.legacy_workspace_checkout(&self.workspace) == Some(self.root.as_path())
            } else {
                app.repository_card
                    .review_checkout(&self.workspace, Some(&self.root))
                    .is_some()
            }
    }

    fn workspace_checkout(&self) -> bool {
        self.workspace.starts_with(&self.root)
    }

    fn can_commit(&self, app: &Launcher) -> bool {
        app.pending_commit_repository().is_none()
            && !app.repository_busy(&self.root)
            && (!self.workspace_checkout()
                || (app.workspace_has_checkout()
                    && app.repository_root(&self.workspace) == self.root))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RemoteAction {
    Fetch,
    Pull,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum Operation {
    Remote(RemoteAction),
    Index { path: String, staged: bool },
    DiscardFile { path: String },
    DiscardAll,
    Checkout,
}

impl RemoteAction {
    fn label(self) -> &'static str {
        match self {
            Self::Fetch => "Fetch",
            Self::Pull => "Pull",
        }
    }

    fn unavailable(self, status: &RepoStatus) -> Option<String> {
        match self {
            Self::Pull if status.upstream.is_none() => Some(tr!("repositories.upstream_required")),
            Self::Pull if status.uncommitted != 0 => Some(tr!("repositories.clean_required")),
            _ => None,
        }
    }

    fn failure(self, detail: &str) -> String {
        // Never reflect an RPC error containing a remote URL in the UI.
        if detail.contains("Git operation already in progress") {
            tr!("repositories.busy")
        } else if detail.contains("requires a clean working tree") {
            tr!("repositories.clean_required")
        } else if detail.contains("requires a remote upstream") {
            tr!("repositories.upstream_required")
        } else if detail.contains("cannot fast-forward") {
            tr!("repositories.diverged")
        } else if detail.contains("operation timed out") {
            tr!("repositories.timeout")
        } else if detail.contains("repository unavailable") {
            tr!("repositories.unavailable")
        } else {
            tr!("repositories.sync_failed", action = self.label())
        }
    }
}

pub(super) struct RowControls {
    pub(super) remote: Div,
    pub(super) reviews: Div,
}

impl Launcher {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn repository_actions_menu(
        &self,
        site: CardSite,
        root: &Path,
        label: SharedString,
        status: Option<&RepoStatus>,
        include_remote: bool,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let workspace = self.selected_workspace_path().or_else(|| {
            self.selected_project()
                .map(|project| project.path.as_path())
        })?;
        let target = RowTarget {
            site,
            session: self.state.selected_session,
            workspace: workspace.to_owned(),
            root: root.to_owned(),
            legacy: self
                .repository_card
                .snapshot(workspace)?
                .legacy_checkout
                .is_some(),
        };
        let prefix = site.slot_prefix();
        let handle = self.menu_handle(
            format!("{prefix}-repository-actions-{}", root.display()),
            cx,
        );
        let commit_pending = self.pending_commit_repository() == Some(root);
        let commit_label = if commit_pending {
            self.commit_operation_status_label()?
        } else if target.workspace_checkout() {
            tr!("environment.commit_or_push")
        } else {
            tr!("commit.commit")
        };
        let compare_label = tr!("environment.compare_branch");
        let discard_label = tr!("repositories.discard_all");
        let busy = self.repository_busy(root);
        let discard_pending = self.repository_discard_pending(root);
        let trigger = button(
            SharedString::from(format!("{prefix}-repository-more-{}", root.display())),
            ButtonVariant::Ghost,
            ButtonSize::Sm,
            false,
            &theme,
        )
        .size(sp(23.0))
        .px(px(0.0))
        .when(handle.is_open(), |el| el.bg(theme.overlay_strong))
        .tooltip(Tooltip::text(format!(
            "{label} · {commit_label} · {compare_label}"
        )))
        .child(
            if commit_pending || (include_remote && busy) || (include_remote && discard_pending) {
                motion::spin_slow(icon("icons/loader-circle.svg", 14.0, theme.text_secondary))
            } else {
                icon("icons/ellipsis.svg", 14.0, theme.text_secondary).into_any_element()
            },
        );
        let can_commit = target.can_commit(self);
        let can_discard = !busy && status.is_some_and(|s| s.uncommitted > 0);
        let show_discard = status.is_some();
        let can_pull =
            !busy && status.is_some_and(|status| RemoteAction::Pull.unavailable(status).is_none());
        let weak = cx.entity().downgrade();
        Some(dropdown_menu(
            trigger,
            SharedString::from(format!(
                "{prefix}-repository-actions-menu-{}",
                root.display()
            )),
            &handle,
            MenuAlign::BelowRight,
            move |_| {
                let commit_target = target.clone();
                let commit_weak = weak.clone();
                let compare_target = target.clone();
                let compare_weak = weak.clone();
                let mut items = vec![
                    MenuItem::Header(label.clone()),
                    MenuItem::new(commit_label.clone(), move |window, cx| {
                        let _ = commit_weak.update(cx, |app, cx| {
                            if !commit_target.is_current(app) || !commit_target.can_commit(app) {
                                return;
                            }
                            if commit_target.workspace_checkout() {
                                app.open_commit_dialog(window, cx);
                            } else {
                                app.open_review_commit_dialog(
                                    commit_target.workspace.clone(),
                                    commit_target.root.clone(),
                                    false,
                                    window,
                                    cx,
                                );
                            }
                        });
                    })
                    .icon("icons/git-commit-horizontal.svg")
                    .disabled(!can_commit),
                    MenuItem::new(compare_label.clone(), move |_, cx| {
                        let _ = compare_weak.update(cx, |app, cx| {
                            if compare_target.is_current(app) {
                                app.open_review(
                                    (!compare_target.legacy).then(|| compare_target.root.clone()),
                                    ReviewDiffSource::Branch,
                                    cx,
                                );
                            }
                        });
                    })
                    .icon("icons/git-branch.svg"),
                ];
                if show_discard {
                    let discard_target = target.clone();
                    let discard_weak = weak.clone();
                    let discard_repo_label = label.to_string();
                    items.push(MenuItem::Separator);
                    items.push(
                        MenuItem::new(discard_label.clone(), move |window, cx| {
                            let _ = discard_weak.update(cx, |app, cx| {
                                if discard_target.is_current(app) {
                                    app.confirm_discard_repository_changes(
                                        discard_target.workspace.clone(),
                                        discard_target.root.clone(),
                                        discard_repo_label.clone(),
                                        launcher_client::DiscardScope::All,
                                        window,
                                        cx,
                                    );
                                }
                            });
                        })
                        .icon("icons/rewind.svg")
                        .disabled(!can_discard),
                    );
                }
                if include_remote {
                    items.push(MenuItem::Separator);
                    for (op, glyph, enabled) in [
                        (RemoteAction::Fetch, "icons/cloud-download.svg", !busy),
                        (RemoteAction::Pull, "icons/download.svg", can_pull),
                    ] {
                        let target = target.clone();
                        let weak = weak.clone();
                        items.push(
                            MenuItem::new(op.label(), move |_, cx| {
                                let _ = weak.update(cx, |app, cx| {
                                    if target.is_current(app) {
                                        app.sync_repository(&target.root, op, cx);
                                    }
                                });
                            })
                            .icon(glyph)
                            .disabled(!enabled),
                        );
                    }
                }
                items
            },
        ))
    }

    pub(super) fn repository_controls(
        &self,
        site: CardSite,
        row: &Row,
        status: &RepoStatus,
        index: usize,
        layout: RowLayout,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> RowControls {
        let prefix = site.slot_prefix();
        let compact = layout.compact();
        let menu_only = layout == RowLayout::MenuOnly;
        let session = self.state.selected_session;
        let pending = self.repository_card.operations.get(&row.root);
        let disabled_by_operation = self.repository_busy(&row.root);
        let discard_button = (!menu_only && status.uncommitted > 0).then(|| {
            let root = row.root.clone();
            let repo_label = row.label.to_string();
            let busy = pending == Some(&Operation::DiscardAll);
            let enabled = !disabled_by_operation;
            let focus =
                self.transcript_control_focus(format!("{prefix}-repository-discard-{index}"), cx);
            let workspace = self
                .selected_workspace_path()
                .or_else(|| {
                    self.selected_project()
                        .map(|project| project.path.as_path())
                })
                .map(Path::to_owned);
            div()
                .id(SharedString::from(format!("{prefix}-discard-{index}")))
                .track_focus(&focus)
                .tab_index(0)
                .tab_stop(enabled)
                .flex()
                .items_center()
                .justify_center()
                .flex_none()
                .size(sp(23.0))
                .rounded(tokens::radius::sm())
                .border_1()
                .border_color(gpui::transparent_black())
                .text_color(theme.text_secondary)
                .when(enabled, |el| {
                    el.cursor_pointer()
                        .hover(|style| {
                            style
                                .bg(theme.danger_soft)
                                .border_color(theme.danger_border())
                                .text_color(theme.danger)
                        })
                        .active(|style| style.bg(theme.danger_soft))
                })
                .when(!enabled && !busy, |el| el.cursor_default().opacity(0.5))
                .focus_visible(|style| style.border_color(theme.accent))
                .tooltip(Tooltip::text(tr!(
                    "repositories.discard_all_tip",
                    repo = row.label.clone()
                )))
                .child(if busy {
                    motion::spin(icon(
                        "icons/loader-circle.svg",
                        tokens::size::ICON_SM,
                        theme.text_tertiary,
                    ))
                } else {
                    icon(
                        "icons/rewind.svg",
                        tokens::size::ICON_SM,
                        theme.text_secondary,
                    )
                    .into_any_element()
                })
                .on_activation(cx, move |this, window, cx| {
                    if enabled
                        && this.state.selected_session == session
                        && let Some(workspace) = workspace.clone()
                    {
                        this.confirm_discard_repository_changes(
                            workspace,
                            root.clone(),
                            repo_label.clone(),
                            launcher_client::DiscardScope::All,
                            window,
                            cx,
                        );
                    }
                })
        });
        let remote = div()
            .flex()
            .items_center()
            .flex_none()
            .gap(px(2.0))
            .children(
                [RemoteAction::Fetch, RemoteAction::Pull]
                    .into_iter()
                    .filter(|_| !menu_only)
                    .map(|op| {
                        let root = row.root.clone();
                        let disabled = op.unavailable(status);
                        let busy = pending == Some(&Operation::Remote(op));
                        let enabled = !disabled_by_operation && disabled.is_none();
                        let label = op.label();
                        let tip = disabled.unwrap_or_else(|| match op {
                            RemoteAction::Fetch => {
                                tr!("repositories.fetch", repo = row.label.clone())
                            }
                            RemoteAction::Pull => {
                                tr!("repositories.pull", repo = row.label.clone())
                            }
                        });
                        let focus = self.transcript_control_focus(
                            format!("{prefix}-repository-{label}-{index}"),
                            cx,
                        );
                        div()
                            .id(SharedString::from(format!("{prefix}-{label}-{index}")))
                            .track_focus(&focus)
                            .tab_index(0)
                            .tab_stop(enabled)
                            .flex()
                            .items_center()
                            .justify_center()
                            .flex_none()
                            .h(sp(23.0))
                            .min_w(sp(23.0))
                            .px(sp(if compact { 2.0 } else { 5.0 }))
                            .rounded(tokens::radius::sm())
                            .border_1()
                            .border_color(gpui::transparent_black())
                            .text_size(tokens::font::subhead())
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text_secondary)
                            .when(enabled, |el| {
                                el.cursor_pointer()
                                    .hover(|style| {
                                        style.bg(theme.overlay_strong).text_color(theme.text)
                                    })
                                    .active(|style| style.bg(theme.overlay_strong))
                            })
                            .when(!enabled && !busy, |el| el.cursor_default().opacity(0.5))
                            .focus_visible(|style| style.border_color(theme.accent))
                            .tooltip(Tooltip::text(tip))
                            .child(if busy {
                                motion::spin(icon(
                                    "icons/loader-circle.svg",
                                    13.0,
                                    theme.text_tertiary,
                                ))
                            } else if compact {
                                let glyph = match op {
                                    RemoteAction::Fetch => "icons/cloud-download.svg",
                                    RemoteAction::Pull => "icons/download.svg",
                                };
                                icon(glyph, 14.0, theme.text_secondary).into_any_element()
                            } else {
                                label.into_any_element()
                            })
                            .on_activation(cx, move |this, _, cx| {
                                if enabled && this.state.selected_session == session {
                                    this.sync_repository(&root, op, cx);
                                }
                            })
                    }),
            )
            .children(discard_button)
            .children(self.repository_actions_menu(
                site,
                &row.root,
                row.label.clone(),
                Some(status),
                menu_only,
                theme,
                cx,
            ));
        let reviews = div()
            .flex()
            .min_w_0()
            .flex_1()
            .items_center()
            .justify_between()
            .gap(sp(4.0))
            .children(
                [
                    (
                        "review-changes",
                        ReviewDiffSource::Uncommitted,
                        tr!("diff.source_uncommitted"),
                        status.uncommitted > 0,
                        status.uncommitted_additions,
                        status.uncommitted_deletions,
                    ),
                    (
                        "review-staged",
                        ReviewDiffSource::Staged,
                        tr!("diff.source_staged"),
                        status.staged > 0,
                        status.staged_additions,
                        status.staged_deletions,
                    ),
                ]
                .into_iter()
                .map(|(id, source, label, has_changes, additions, deletions)| {
                    let root = row.root.clone();
                    let focus = self.transcript_control_focus(format!("{prefix}-{id}-{index}"), cx);
                    let tip = tr!(
                        "repositories.review",
                        repo = row.label.clone(),
                        source = &label
                    );
                    let tip = if source == ReviewDiffSource::Uncommitted {
                        format!(
                            "{}\n{}",
                            tip,
                            tr!(
                                "repositories.changes",
                                uncommitted_add = status.uncommitted_additions,
                                uncommitted_del = status.uncommitted_deletions,
                                unstaged_add = status.unstaged_additions,
                                unstaged_del = status.unstaged_deletions,
                                staged_add = status.staged_additions,
                                staged_del = status.staged_deletions,
                            )
                        )
                    } else {
                        tip
                    };
                    div()
                        .id(SharedString::from(format!("{prefix}-{id}-{index}")))
                        .track_focus(&focus)
                        .tab_index(0)
                        .tab_stop(true)
                        .min_w_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .gap(sp(4.0))
                        .px(sp(if compact { 3.0 } else { 6.0 }))
                        .h(sp(23.0))
                        .rounded(tokens::radius::sm())
                        .border_1()
                        .border_color(gpui::transparent_black())
                        .cursor_pointer()
                        .text_color(theme.text_secondary)
                        .when(has_changes, |el| el.bg(theme.overlay))
                        .hover(|style| style.bg(theme.overlay_strong).text_color(theme.text))
                        .active(|style| style.border_color(theme.border_strong))
                        .focus_visible(|style| style.border_color(theme.accent))
                        .tooltip(Tooltip::text(tip))
                        .child(div().min_w_0().truncate().child(label))
                        .child(
                            div()
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap(sp(3.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(
                                    div()
                                        .text_color(if additions > 0 {
                                            theme.success
                                        } else {
                                            theme.text_tertiary
                                        })
                                        .child(format!("+{additions}")),
                                )
                                .child(
                                    div()
                                        .text_color(if deletions > 0 {
                                            theme.danger
                                        } else {
                                            theme.text_tertiary
                                        })
                                        .child(format!("-{deletions}")),
                                ),
                        )
                        .on_activation(cx, move |this, _, cx| {
                            if this.state.selected_session == session
                                && this.has_review_repository(&root)
                            {
                                this.open_review(Some(root.clone()), source, cx);
                            }
                        })
                }),
            );
        RowControls { remote, reviews }
    }

    pub(super) fn has_review_repository(&self, root: &Path) -> bool {
        self.selected_workspace_path()
            .or_else(|| self.selected_project().map(|p| p.path.as_path()))
            .and_then(|cwd| self.repository_card.snapshot(cwd))
            .is_some_and(|snapshot| snapshot.index_of(root).is_some())
    }

    /// A task may start in a subdirectory. Its ordinary commit/checkout must
    /// share a lock with review actions on the enclosing checkout, never with
    /// the first arbitrary child of a plain directory.
    pub(in crate::app) fn repository_root<'a>(&'a self, path: &'a Path) -> &'a Path {
        self.visible_branch_snapshot
            .as_ref()
            .filter(|(workspace, _)| workspace == path)
            .map(|(_, snapshot)| snapshot.repository.as_path())
            .or_else(|| {
                self.repository_card
                    .review_checkout(path, None)
                    .map(|(root, _)| root)
            })
            .unwrap_or(path)
    }

    pub(in crate::app) fn repository_busy(&self, path: &Path) -> bool {
        let root = self.repository_root(path);
        self.repository_card.operations.contains_key(root)
            || self.pending_commit_repository() == Some(root)
    }

    pub(in crate::app) fn checkout_pending(&self, path: &Path) -> bool {
        self.repository_card
            .operations
            .get(self.repository_root(path))
            == Some(&Operation::Checkout)
    }

    pub(in crate::app) fn reserve_checkout(&mut self, workspace: &Path) -> Option<PathBuf> {
        if self.repository_busy(workspace) {
            return None;
        }
        let root = self.repository_root(workspace).to_owned();
        self.repository_card
            .operations
            .insert(root.clone(), Operation::Checkout);
        Some(root)
    }

    pub(in crate::app) fn release_checkout(&mut self, root: &Path) {
        self.repository_card.operations.remove(root);
    }

    pub(in crate::app) fn file_action_pending(&self, root: &Path, file: &str, stage: bool) -> bool {
        matches!(self.repository_card.operations.get(root),
            Some(Operation::Index {path, staged}) if path == file && *staged == stage)
    }

    pub(in crate::app) fn file_discard_pending(&self, root: &Path, file: &str) -> bool {
        matches!(self.repository_card.operations.get(root),
            Some(Operation::DiscardFile { path }) if path == file)
    }

    pub(in crate::app) fn repository_discard_pending(&self, root: &Path) -> bool {
        matches!(
            self.repository_card.operations.get(root),
            Some(Operation::DiscardAll)
        )
    }

    /// Some tasks start inside a checkout and others contain several. Drop
    /// both cache keys, but don't move a different review's scroll position.
    pub(in crate::app) fn refresh_changed_repository(
        &mut self,
        workspace: &Path,
        root: &Path,
        cx: &mut Context<Self>,
    ) {
        for path in [workspace, root] {
            let key = path.to_owned();
            self.branch_snapshots.invalidate(&key);
            self.repository_card.queries.invalidate(&key);
        }
        let current = self
            .selected_workspace_path()
            .or_else(|| self.selected_project().map(|p| p.path.as_path()));
        if current.is_some_and(|path| {
            path == workspace || path.starts_with(root) || root.starts_with(path)
        }) {
            if self
                .active_review_repository()
                .is_some_and(|selected| selected != root)
            {
                self.refresh_revealed_repositories();
            } else if self.selected_workspace_path().is_some() {
                self.invalidate_workspace_queries(cx);
            } else {
                self.refresh_workspace_surfaces(cx);
            }
        }
        cx.notify();
    }

    pub(in crate::app) fn set_review_file_staged(
        &mut self,
        workspace: PathBuf,
        root: PathBuf,
        path: String,
        staged: bool,
        cx: &mut Context<Self>,
    ) {
        if self.repository_busy(&root) || !self.has_review_repository(&root) {
            return;
        }
        let Some((_, label)) = self
            .repository_card
            .review_checkout(&workspace, Some(&root))
        else {
            return;
        };
        let label = label.to_owned();
        let operation = WorkspaceOperation::SetReviewFileStaged {
            cwd: workspace.clone(),
            repository: root.clone(),
            relative_path: PathBuf::from(&path),
            staged,
        };
        let client = launcher_client::WorkspaceClient::supervised(&self.daemon);
        self.repository_card.operations.insert(
            root.clone(),
            Operation::Index {
                path: path.clone(),
                staged,
            },
        );
        cx.notify();
        cx.spawn(async move |launcher, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { client.request(operation) })
                .await;
            let _ = launcher.update(cx, |this, cx| {
                this.repository_card.operations.remove(&root);
                if !matches!(&result, Ok(WorkspaceResult::Ack)) {
                    let detail = result
                        .err()
                        .map(|error| error.to_string())
                        .unwrap_or_default();
                    this.show_toast(if detail.contains("Git operation already in progress") {
                        tr!("repositories.busy")
                    } else if detail.contains("selected repository") {
                        tr!("repositories.unavailable")
                    } else if staged {
                        tr!("diff.stage_failed", repo = label, path = path)
                    } else {
                        tr!("diff.unstage_failed", repo = label, path = path)
                    });
                }
                this.refresh_changed_repository(&workspace, &root, cx);
            });
        })
        .detach();
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::app) fn confirm_discard_review_file(
        &mut self,
        workspace: PathBuf,
        root: PathBuf,
        label: String,
        path: String,
        scope: launcher_client::DiscardScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.repository_busy(&root) || !self.has_review_repository(&root) {
            return;
        }
        if self.repository_file_has_unsaved_edits(&root, &path) {
            self.show_warning_toast(tr!("repositories.save_before_discard"));
            cx.notify();
            return;
        }
        let (title, detail) = match scope {
            launcher_client::DiscardScope::All => (
                tr!("diff.discard_file_confirm", path = &path),
                tr!("diff.discard_file_detail", repo = &label),
            ),
            launcher_client::DiscardScope::Unstaged => (
                tr!("diff.discard_unstaged_file_confirm", path = &path),
                tr!("diff.discard_unstaged_file_detail", repo = &label),
            ),
        };
        let session = self.state.selected_session;
        let connection = self.daemon.client();
        let client = launcher_client::WorkspaceClient::new(connection.clone());
        let prepare = WorkspaceOperation::PrepareDiscard {
            cwd: workspace.clone(),
            repository: root.clone(),
            relative_path: Some(PathBuf::from(&path)),
            scope,
        };
        let handle = window.window_handle();
        cx.spawn(async move |launcher, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { client.request(prepare) })
                .await;
            let (revision, paths) = match result {
                Ok(launcher_client::WorkspaceResult::DiscardPlan { revision, paths })
                    if !paths.is_empty() =>
                {
                    (revision, paths)
                }
                other => {
                    let _ = launcher.update(cx, |this, cx| {
                        this.show_warning_toast(
                            other
                                .err()
                                .map(|e| e.to_string())
                                .unwrap_or_else(|| tr!("repositories.save_before_discard")),
                        );
                        cx.notify();
                    });
                    return;
                }
            };
            let summary = paths
                .iter()
                .take(12)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            let more = if paths.len() > 12 {
                format!("\n… (+{})", paths.len() - 12)
            } else {
                String::new()
            };
            let detail = format!("{detail}\n\n{summary}{more}");
            let Ok(decision) = handle.update(cx, |_, window, cx| {
                window.prompt(
                    gpui::PromptLevel::Warning,
                    &title,
                    Some(&detail),
                    &[
                        gpui::PromptButton::cancel(tr!("common.cancel")),
                        gpui::PromptButton::new(tr!("diff.discard")),
                    ],
                    cx,
                )
            }) else {
                return;
            };
            if decision.await != Ok(1) {
                return;
            }
            let _ = launcher.update(cx, |this, cx| {
                if this.state.selected_session != session
                    || !connection.same_connection(&this.daemon.client())
                {
                    return;
                }
                this.discard_review_file(workspace, root, label, path, scope, revision, cx);
            });
        })
        .detach();
    }

    fn discard_review_file(
        &mut self,
        workspace: PathBuf,
        root: PathBuf,
        label: String,
        path: String,
        scope: launcher_client::DiscardScope,
        revision: String,
        cx: &mut Context<Self>,
    ) {
        if self.repository_busy(&root) || !self.has_review_repository(&root) {
            return;
        }
        if self.repository_file_has_unsaved_edits(&root, &path) {
            self.show_warning_toast(tr!("repositories.save_before_discard"));
            cx.notify();
            return;
        }
        let operation = WorkspaceOperation::DiscardReviewFile {
            cwd: workspace.clone(),
            repository: root.clone(),
            relative_path: PathBuf::from(&path),
            expected_revision: Some(revision),
            scope,
        };
        let client = launcher_client::WorkspaceClient::supervised(&self.daemon);
        self.repository_card
            .operations
            .insert(root.clone(), Operation::DiscardFile { path: path.clone() });
        cx.notify();
        cx.spawn(async move |launcher, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { client.request(operation) })
                .await;
            let _ = launcher.update(cx, |this, cx| {
                this.repository_card.operations.remove(&root);
                let success = matches!(&result, Ok(WorkspaceResult::Ack));
                if success {
                    this.show_success_toast(tr!("diff.discarded_file", path = &path));
                } else {
                    let detail = result
                        .err()
                        .map(|error| error.to_string())
                        .unwrap_or_default();
                    this.show_toast(if detail.contains("Git operation already in progress") {
                        tr!("repositories.busy")
                    } else if detail.contains("selected repository") {
                        tr!("repositories.unavailable")
                    } else {
                        tr!("diff.discard_failed", repo = &label, path = &path)
                    });
                }
                this.refresh_changed_repository(&workspace, &root, cx);
                if success
                    && this.selected_workspace_path().is_some_and(|current| {
                        current.starts_with(&root) || root.starts_with(current)
                    })
                {
                    this.reload_clean_right_panel_file_editors(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(in crate::app) fn confirm_discard_repository_changes(
        &mut self,
        workspace: PathBuf,
        root: PathBuf,
        label: String,
        scope: launcher_client::DiscardScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.repository_busy(&root) || !self.has_review_repository(&root) {
            return;
        }
        if self.repository_has_unsaved_files(&root) {
            self.show_warning_toast(tr!("repositories.save_before_discard"));
            cx.notify();
            return;
        }
        let (title, detail) = match scope {
            launcher_client::DiscardScope::All => (
                tr!("repositories.discard_all_confirm", repo = &label),
                tr!("repositories.discard_all_detail"),
            ),
            launcher_client::DiscardScope::Unstaged => (
                tr!("repositories.discard_unstaged_all_confirm", repo = &label),
                tr!("repositories.discard_unstaged_all_detail"),
            ),
        };
        let session = self.state.selected_session;
        let connection = self.daemon.client();
        let client = launcher_client::WorkspaceClient::new(connection.clone());
        let prepare = WorkspaceOperation::PrepareDiscard {
            cwd: workspace.clone(),
            repository: root.clone(),
            relative_path: None,
            scope,
        };
        let handle = window.window_handle();
        cx.spawn(async move |launcher, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { client.request(prepare) })
                .await;
            let (revision, paths) = match result {
                Ok(launcher_client::WorkspaceResult::DiscardPlan { revision, paths })
                    if !paths.is_empty() =>
                {
                    (revision, paths)
                }
                other => {
                    let _ = launcher.update(cx, |this, cx| {
                        this.show_warning_toast(
                            other
                                .err()
                                .map(|e| e.to_string())
                                .unwrap_or_else(|| tr!("repositories.save_before_discard")),
                        );
                        cx.notify();
                    });
                    return;
                }
            };
            let summary = paths
                .iter()
                .take(12)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            let more = if paths.len() > 12 {
                format!("\n… (+{})", paths.len() - 12)
            } else {
                String::new()
            };
            let detail = format!("{detail}\n\n{summary}{more}");
            let Ok(decision) = handle.update(cx, |_, window, cx| {
                window.prompt(
                    gpui::PromptLevel::Warning,
                    &title,
                    Some(&detail),
                    &[
                        gpui::PromptButton::cancel(tr!("common.cancel")),
                        gpui::PromptButton::new(tr!("diff.discard_all")),
                    ],
                    cx,
                )
            }) else {
                return;
            };
            if decision.await != Ok(1) {
                return;
            }
            let _ = launcher.update(cx, |this, cx| {
                if this.state.selected_session != session
                    || !connection.same_connection(&this.daemon.client())
                {
                    return;
                }
                this.discard_repository_changes(workspace, root, label, scope, revision, cx);
            });
        })
        .detach();
    }

    fn discard_repository_changes(
        &mut self,
        workspace: PathBuf,
        root: PathBuf,
        label: String,
        scope: launcher_client::DiscardScope,
        revision: String,
        cx: &mut Context<Self>,
    ) {
        if self.repository_busy(&root) || !self.has_review_repository(&root) {
            return;
        }
        if self.repository_has_unsaved_files(&root) {
            self.show_warning_toast(tr!("repositories.save_before_discard"));
            cx.notify();
            return;
        }
        let operation = WorkspaceOperation::DiscardRepositoryChanges {
            cwd: workspace.clone(),
            repository: root.clone(),
            expected_revision: Some(revision),
            scope,
        };
        let client = launcher_client::WorkspaceClient::supervised(&self.daemon);
        self.repository_card
            .operations
            .insert(root.clone(), Operation::DiscardAll);
        cx.notify();
        cx.spawn(async move |launcher, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { client.request(operation) })
                .await;
            let _ = launcher.update(cx, |this, cx| {
                this.repository_card.operations.remove(&root);
                let success = matches!(&result, Ok(WorkspaceResult::Ack));
                if success {
                    let message = match scope {
                        launcher_client::DiscardScope::All => {
                            tr!("repositories.discarded_all", repo = &label)
                        }
                        launcher_client::DiscardScope::Unstaged => {
                            tr!("repositories.discarded_unstaged_all", repo = &label)
                        }
                    };
                    this.show_success_toast(message);
                } else {
                    let detail = result
                        .err()
                        .map(|error| error.to_string())
                        .unwrap_or_default();
                    this.show_toast(if detail.contains("Git operation already in progress") {
                        tr!("repositories.busy")
                    } else if detail.contains("selected repository") {
                        tr!("repositories.unavailable")
                    } else {
                        tr!("repositories.discard_failed", repo = &label)
                    });
                }
                this.refresh_changed_repository(&workspace, &root, cx);
                if success
                    && this.selected_workspace_path().is_some_and(|current| {
                        current.starts_with(&root) || root.starts_with(current)
                    })
                {
                    this.reload_clean_right_panel_file_editors(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn sync_repository(&mut self, root: &Path, op: RemoteAction, cx: &mut Context<Self>) {
        if self.repository_busy(root) {
            return;
        }
        if op == RemoteAction::Pull && self.repository_has_unsaved_files(root) {
            self.show_warning_toast(tr!("repositories.save_first"));
            cx.notify();
            return;
        }
        let Some(workspace) = self
            .selected_workspace_path()
            .or_else(|| self.selected_project().map(|p| p.path.as_path()))
            .map(Path::to_owned)
        else {
            return;
        };
        let Some(snapshot) = self.repository_card.snapshot(&workspace) else {
            return;
        };
        let Some(row) = snapshot.index_of(root).and_then(|i| snapshot.rows.get(i)) else {
            return;
        };
        if row
            .status
            .as_ref()
            .is_none_or(|status| op.unavailable(status).is_some())
        {
            return;
        }
        let label = row.label.clone();
        let root = root.to_owned();
        let cwd = root.clone();
        let client = launcher_client::WorkspaceClient::supervised(&self.daemon);
        self.repository_card
            .operations
            .insert(root.clone(), Operation::Remote(op));
        cx.notify();
        cx.spawn(async move |launcher, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    client.request(match op {
                        RemoteAction::Fetch => WorkspaceOperation::Fetch { cwd },
                        RemoteAction::Pull => WorkspaceOperation::Pull { cwd },
                    })
                })
                .await;
            let _ = launcher.update(cx, |this, cx| {
                this.repository_card.operations.remove(&root);
                let success = matches!(&result, Ok(WorkspaceResult::Ack));
                if success {
                    let message = match op {
                        RemoteAction::Fetch => tr!("repositories.fetched", repo = label),
                        RemoteAction::Pull => tr!("repositories.pulled", repo = label),
                    };
                    this.show_success_toast(message);
                } else {
                    let detail = result.err().map(|e| e.to_string()).unwrap_or_default();
                    this.show_toast(format!("{} · {}", label, op.failure(&detail)));
                }
                // Even a refused pull can update tracking refs.
                this.refresh_changed_repository(&workspace, &root, cx);
                if op == RemoteAction::Pull
                    && success
                    && this
                        .selected_workspace_path()
                        .is_some_and(|path| path.starts_with(&root) || root.starts_with(path))
                {
                    this.reload_clean_right_panel_file_editors(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overview_folds_remote_actions_only_when_the_row_is_narrow() {
        let inset = tokens::size::WINDOW_EDGE_INSET + 2.0 + 2.0 * tokens::space::LG;
        let overview = |width: f32| RowLayout::for_width(CardSite::Overview, width - inset);
        assert_eq!(overview(280.0), RowLayout::MenuOnly);
        assert_eq!(overview(410.0), RowLayout::Compact);
        assert_eq!(overview(460.0), RowLayout::LocalBranch);
        assert_eq!(overview(540.0), RowLayout::Full);
        assert_eq!(
            RowLayout::for_width(CardSite::Greeting, 240.0),
            RowLayout::Compact
        );
    }

    #[test]
    fn only_the_enclosing_checkout_can_include_unstaged_files() {
        let workspace_checkout = |workspace: &str, root: &str| {
            RowTarget {
                site: CardSite::Overview,
                session: None,
                workspace: workspace.into(),
                root: root.into(),
                legacy: false,
            }
            .workspace_checkout()
        };
        assert!(workspace_checkout("app", "app"));
        assert!(workspace_checkout("app/src", "app"));
        assert!(!workspace_checkout("app", "app/.launcher-cache/cua-host"));
        assert!(!workspace_checkout("parent", "parent/only-child"));
    }
}
