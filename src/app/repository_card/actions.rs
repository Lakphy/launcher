//! Row actions keep the clicked checkout independent of the task's cwd.
use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RemoteAction {
    Fetch,
    Pull,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum Operation {
    Remote(RemoteAction),
    Index { path: String, staged: bool },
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
    pub(super) fn repository_controls(
        &self,
        site: CardSite,
        row: &Row,
        status: &RepoStatus,
        index: usize,
        compact: bool,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> RowControls {
        let prefix = site.slot_prefix();
        let session = self.state.selected_session;
        let pending = self.repository_card.operations.get(&row.root);
        let disabled_by_operation = self.repository_busy(&row.root);
        let remote = div()
            .flex()
            .items_center()
            .flex_none()
            .gap(px(2.0))
            .children(
                [RemoteAction::Fetch, RemoteAction::Pull]
                    .into_iter()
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
            );
        let reviews = div()
            .flex()
            .min_w_0()
            .flex_1()
            .items_center()
            .justify_between()
            .gap(sp(2.0))
            .children(
                [
                    (
                        "review-changes",
                        ReviewDiffSource::Uncommitted,
                        tr!("diff.source_uncommitted"),
                        status.uncommitted,
                        theme.warning,
                    ),
                    (
                        "review-staged",
                        ReviewDiffSource::Staged,
                        tr!("diff.source_staged"),
                        status.staged,
                        theme.success,
                    ),
                ]
                .into_iter()
                .map(|(id, source, label, count, tone)| {
                    let root = row.root.clone();
                    let focus = self
                        .transcript_control_focus(format!("{prefix}-{id}-{index}"), cx);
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
                                total = status.uncommitted,
                                unstaged = status.unstaged,
                                staged = status.staged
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
                        .px(sp(if compact { 2.0 } else { 6.0 }))
                        .h(sp(23.0))
                        .rounded(tokens::radius::sm())
                        .border_1()
                        .border_color(gpui::transparent_black())
                        .cursor_pointer()
                        .text_color(theme.text_secondary)
                        .when(count > 0, |el| el.bg(theme.overlay))
                        .hover(|style| style.bg(theme.overlay_strong).text_color(theme.text))
                        .active(|style| style.border_color(theme.border_strong))
                        .focus_visible(|style| style.border_color(theme.accent))
                        .tooltip(Tooltip::text(tip))
                        .child(div().min_w_0().truncate().child(label))
                        .child(
                            div()
                                .flex_none()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(if count == 0 {
                                    theme.text_tertiary
                                } else {
                                    tone
                                })
                                .child(count.to_string()),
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
        let client = launcher_client::WorkspaceClient::new(self.daemon.client());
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
        let client = launcher_client::WorkspaceClient::new(self.daemon.client());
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
