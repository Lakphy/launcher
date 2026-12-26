use super::*;

enum BranchOperation {
    Checkout(String),
    Create(String),
}

#[derive(PartialEq, Eq)]
pub(super) struct BranchPickerTarget {
    server: launcher_client::profiles::ServerKey,
    session_id: Uuid,
    workspace: PathBuf,
    repository: PathBuf,
    planned: bool,
}

/// Non-recursive, on the daemon host. Call only from a background executor.
pub(super) fn inspect_checkout(
    client: &launcher_client::WorkspaceClient,
    cwd: PathBuf,
) -> anyhow::Result<Option<BranchSnapshot>> {
    match client.request(launcher_client::WorkspaceOperation::InspectBranches {
        cwd,
        recursive: None,
    })? {
        launcher_client::WorkspaceResult::Branches { snapshot } => Ok(snapshot),
        _ => anyhow::bail!("the daemon returned an invalid branch response"),
    }
}

/// A restored draft may be submitted before its first checkout inspection
/// arrives. Only such plans need an extra check on the background executor.
pub(super) struct SubmissionWorkspace {
    pub(super) workspace: SessionWorkspace,
    verify_checkout: bool,
}

impl SubmissionWorkspace {
    fn new(
        workspace: &SessionWorkspace,
        projectless: bool,
        inspection: Option<&Result<Option<BranchSnapshot>, String>>,
    ) -> Self {
        let planned = matches!(workspace, SessionWorkspace::NewWorktree { .. });
        let unavailable = planned && (projectless || matches!(inspection, Some(Ok(None))));
        Self {
            workspace: if unavailable {
                SessionWorkspace::Local
            } else {
                workspace.clone()
            },
            verify_checkout: planned && !unavailable && !matches!(inspection, Some(Ok(Some(_)))),
        }
    }

    pub(super) fn resolve(
        self,
        inspect: impl FnOnce() -> anyhow::Result<bool>,
    ) -> anyhow::Result<SessionWorkspace> {
        // A transport error must never redirect an isolated task into the
        // user's ordinary checkout.
        if self.verify_checkout && !inspect()? {
            return Ok(SessionWorkspace::Local);
        }
        Ok(self.workspace)
    }
}

impl Launcher {
    /// Only the branch picker populates this snapshot, and it skips
    /// projectless tasks. Nested repositories do not qualify here.
    pub(super) fn workspace_has_checkout(&self) -> bool {
        self.server
            .git
            .visible_branch_snapshot
            .as_ref()
            .is_some_and(|(path, _)| self.selected_workspace_path() == Some(path.as_path()))
    }

    pub(super) fn workspace_for_submission(
        &self,
        session: &AgentSession,
        project: &Project,
    ) -> SubmissionWorkspace {
        let planned = matches!(session.workspace, SessionWorkspace::NewWorktree { .. });
        let cached = planned
            .then(|| self.server.git.branch_snapshots.peek(&project.path))
            .flatten();
        SubmissionWorkspace::new(
            &session.workspace,
            planned && project.is_projectless(),
            cached.as_deref(),
        )
    }

    /// Discard a stale plan on the selected draft, never a materialized
    /// worktree or the workspace owned by an in-flight submission.
    pub(super) fn reconcile_planned_worktree(&mut self) -> bool {
        let Some(session) = self.selected_session() else {
            return false;
        };
        if !matches!(session.workspace, SessionWorkspace::NewWorktree { .. })
            || session.is_busy()
            || self.server.promptless_runtime_starts.contains(&session.id)
        {
            return false;
        }
        let Some(project) = self
            .selected_project()
            .filter(|p| p.id == session.project_id)
        else {
            return false;
        };
        if !self
            .workspace_for_submission(session, project)
            .workspace
            .is_local()
        {
            return false;
        }
        let Some(session) = self.selected_session_mut() else {
            return false;
        };
        session.workspace = SessionWorkspace::Local;
        true
    }

    pub(super) fn current_branch_picker_target(&self) -> Option<BranchPickerTarget> {
        let session = self.selected_session()?;
        let workspace = self.workspace_path_for_session(session)?;
        let (path, snapshot) = self.server.git.visible_branch_snapshot.as_ref()?;
        (path == workspace).then(|| BranchPickerTarget {
            server: self.server.key(),
            session_id: session.id,
            workspace: path.clone(),
            repository: snapshot.repository.clone(),
            planned: matches!(session.workspace, SessionWorkspace::NewWorktree { .. }),
        })
    }

    fn branch_picker_current(&self) -> bool {
        let Some(target) = self.branch_picker_target.as_ref() else {
            return false;
        };
        self.current_branch_picker_target().as_ref() == Some(target)
            && self
                .selected_session()
                .is_some_and(|session| !session.is_busy())
            && !self
                .server
                .promptless_runtime_starts
                .contains(&target.session_id)
            && !self.repository_busy(&target.repository)
    }

    pub(super) fn sync_branch_picker_rows(&self, rows: &[crate::git_branch::BranchEntry]) {
        let mut cached = self.branch_picker_row_cache.borrow_mut();
        if cached.as_slice() == rows {
            return;
        }
        *cached = rows.to_vec();
        self.branch_picker_list_state
            .reset_with_uniform_height(rows.len(), px(BRANCH_PICKER_ROW_HEIGHT));
    }

    /// Read the selected workspace's cached Git branches, starting one
    /// background fetch on a miss. The previous selected-path snapshot remains
    /// drawable while an invalidation is being refreshed.
    pub(super) fn branch_snapshot_for_workspace(
        &mut self,
        workspace_path: &std::path::Path,
        cx: &mut Context<Self>,
    ) -> Option<BranchSnapshot> {
        let workspace_path = workspace_path.to_path_buf();
        let fallback = self
            .server
            .git
            .visible_branch_snapshot
            .as_ref()
            .filter(|(path, _)| path == &workspace_path)
            .map(|(_, snapshot)| snapshot.clone());

        let git = &mut self.server.git;
        match git
            .branch_requests
            .read(&mut git.branch_snapshots, &workspace_path)
        {
            Query::Ready(result) => match result.as_ref() {
                Ok(Some(snapshot)) => {
                    let snapshot = snapshot.clone();
                    self.cache_sidebar_branch_label(&workspace_path, snapshot.display_branch());
                    self.server.git.visible_branch_snapshot =
                        Some((workspace_path, snapshot.clone()));
                    Some(snapshot)
                }
                Ok(None) => {
                    self.cache_sidebar_branch_label(&workspace_path, None);
                    if self
                        .server
                        .git
                        .visible_branch_snapshot
                        .as_ref()
                        .is_some_and(|(path, _)| path == &workspace_path)
                    {
                        self.server.git.visible_branch_snapshot = None;
                    }
                    None
                }
                Err(_) => fallback,
            },
            Query::Pending => fallback,
            Query::Missing(token) => {
                let fetch_path = workspace_path.clone();
                let source = self.server.applied_connection();
                let workspace = launcher_client::WorkspaceClient::new(source.client.clone());
                cx.spawn(async move |launcher, cx| {
                    let result = cx
                        .background_executor()
                        .spawn({
                            let fetch_path = fetch_path.clone();
                            async move {
                                inspect_checkout(&workspace, fetch_path)
                                    .map_err(|error| error.to_string())
                            }
                        })
                        .await;
                    let _ = launcher.update(cx, |launcher, cx| {
                        if !launcher.server.accepts(&source) {
                            return;
                        }
                        if launcher.server.git.branch_requests.finish(&token).is_some() {
                            // Retry the current footer on the next frame, even
                            // when the invalidated response below is rejected.
                            cx.notify();
                        }
                        if !launcher
                            .server
                            .git
                            .branch_snapshots
                            .fulfill(token, result.clone())
                        {
                            return;
                        }
                        match &result {
                            Ok(Some(snapshot)) => launcher
                                .cache_sidebar_branch_label(&fetch_path, snapshot.display_branch()),
                            Ok(None) => launcher.cache_sidebar_branch_label(&fetch_path, None),
                            Err(_) => {}
                        }
                        let selected = launcher
                            .selected_workspace_path()
                            .is_some_and(|path| path == fetch_path);
                        if selected {
                            match result {
                                Ok(Some(snapshot)) => {
                                    let mut persisted_branch_changed = false;
                                    if let Some(current) = snapshot.current.as_deref()
                                        && let Some(session) = launcher.selected_session_mut()
                                        && let SessionWorkspace::Worktree { branch, .. } =
                                            &mut session.workspace
                                        && branch != current
                                    {
                                        *branch = current.to_owned();
                                        persisted_branch_changed = true;
                                    }
                                    launcher.server.git.visible_branch_snapshot =
                                        Some((fetch_path, snapshot));
                                    if persisted_branch_changed {
                                        launcher.save();
                                    }
                                }
                                Ok(None) => {
                                    launcher.server.git.visible_branch_snapshot = None;
                                    if launcher.reconcile_planned_worktree() {
                                        launcher.save();
                                    }
                                }
                                Err(_) => {}
                            }
                            cx.notify();
                        }
                    });
                })
                .detach();
                fallback
            }
        }
    }

    fn invalidate_selected_branch(&mut self, cx: &mut Context<Self>) -> Option<PathBuf> {
        let Some(path) = self.selected_workspace_path().map(Path::to_owned) else {
            self.server.git.visible_branch_snapshot = None;
            return None;
        };
        self.server.git.branch_snapshots.invalidate(&path);
        cx.notify();
        Some(path)
    }

    pub(super) fn refresh_selected_branch_snapshot(&mut self, cx: &mut Context<Self>) {
        if let Some(path) = self.invalidate_selected_branch(cx) {
            self.invalidate_repositories(&path);
        }
    }

    /// Batch the footer and the open panel's recursive overview together.
    /// Each footer read also counts changed lines and walks untracked files.
    /// An explicit refresh or turn completion cancels the delayed refresh.
    pub(super) fn refresh_after_workspace_activity(&mut self, cx: &mut Context<Self>) {
        let server = self.server.key();
        if self
            .repository_card
            .activity_refresh
            .as_ref()
            .is_some_and(|(key, _)| *key == server)
            || self.selected_project().is_none_or(Project::is_projectless)
        {
            return;
        }
        let Some(path) = self.selected_workspace_path().map(Path::to_owned) else {
            return;
        };
        let source = self.server.applied_connection();
        let task = cx.spawn(async move |launcher, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                // Let a slow scan publish before requesting a follow-up. A
                // steady stream of commands must not starve the first result.
                if !launcher
                    .read_with(cx, |this, _| {
                        this.server.accepts(&source)
                            && this.selected_workspace_path() == Some(path.as_path())
                            && (this.server.git.branch_snapshots.is_loading(&path)
                                || (this.right_panel_visible
                                    && this.server.git.repositories.is_loading(&path)))
                    })
                    .unwrap_or(false)
                {
                    break;
                }
            }
            let _ = launcher.update(cx, |this, cx| {
                // Explicit invalidation cancels queued timers. Detach this
                // timer before invalidating from within its own callback.
                if !this.server.accepts(&source) {
                    return;
                }
                if let Some((_, task)) = this.repository_card.activity_refresh.take() {
                    task.detach();
                }
                if this.selected_workspace_path() == Some(path.as_path()) {
                    this.invalidate_selected_branch(cx);
                    if this.right_panel_visible {
                        this.invalidate_repositories(&path);
                    }
                }
            });
        });
        self.repository_card.activity_refresh = Some((server, task));
    }

    /// Select an existing branch. A planned worktree remembers it as the base
    /// ref without touching the ordinary checkout; concrete workspaces run a
    /// real `git switch` on the background executor.
    ///
    /// `true` asks the caller to dismiss the picker after this entity update
    /// ends. Closing sooner runs the toggle observer, which re-enters `Launcher`
    /// and double-leases the entity.
    pub(super) fn choose_workspace_branch(
        &mut self,
        branch: String,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(session) = self.selected_session() else {
            return false;
        };
        if !self.branch_picker_current() {
            return false;
        }
        if matches!(session.workspace, SessionWorkspace::NewWorktree { .. }) {
            let changed = self.selected_session_mut().is_some_and(|session| {
                let SessionWorkspace::NewWorktree { base_branch } = &mut session.workspace else {
                    return false;
                };
                if base_branch.as_deref() == Some(branch.as_str()) {
                    return false;
                }
                *base_branch = Some(branch);
                true
            });
            if changed {
                self.save();
                cx.notify();
            }
            return true;
        }

        let Some(path) = self
            .selected_workspace_path()
            .map(std::path::Path::to_path_buf)
        else {
            return false;
        };
        if self
            .server
            .git
            .visible_branch_snapshot
            .as_ref()
            .filter(|(snapshot_path, _)| snapshot_path == &path)
            .and_then(|(_, snapshot)| snapshot.current.as_deref())
            == Some(branch.as_str())
        {
            return true;
        }
        self.start_branch_operation(path, BranchOperation::Checkout(branch), cx);
        true
    }

    pub(super) fn begin_branch_creation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.branch_picker_current()
            || self.selected_session().is_none_or(|session| {
                session.is_busy()
                    || matches!(session.workspace, SessionWorkspace::NewWorktree { .. })
            })
        {
            return;
        }
        self.branch_picker_mode = BranchPickerMode::Create;
        self.branch_picker_highlight = None;
        self.branch_create_input
            .update(cx, |input, cx| input.clear(cx));
        let focus = self.branch_create_input.read(cx).focus_handle(cx);
        crate::ui::menu::focus_after_mount(focus, window);
        cx.notify();
    }

    /// Escape from the create form: back to browsing with the filter
    /// refocused — the reverse of [`begin_branch_creation`], with the same
    /// double-frame focus dance because the search field only exists once
    /// the browse body has rendered.
    ///
    /// [`begin_branch_creation`]: Self::begin_branch_creation
    pub(super) fn cancel_branch_creation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.branch_picker_mode = BranchPickerMode::Browse;
        self.branch_picker_highlight = None;
        let focus = self.branch_search.read(cx).focus_handle(cx);
        crate::ui::menu::focus_after_mount(focus, window);
        cx.notify();
    }

    pub(super) fn confirm_branch_creation(&mut self, cx: &mut Context<Self>) -> bool {
        if self.branch_picker_mode != BranchPickerMode::Create
            || !self.branch_picker_current()
            || self.selected_session().is_some_and(|session| {
                matches!(session.workspace, SessionWorkspace::NewWorktree { .. })
            })
        {
            return false;
        }
        let branch = self
            .branch_create_input
            .read(cx)
            .content()
            .trim()
            .to_owned();
        if branch.is_empty() {
            return false;
        }
        let Some(path) = self
            .selected_workspace_path()
            .map(std::path::Path::to_path_buf)
        else {
            return false;
        };
        self.start_branch_operation(path, BranchOperation::Create(branch), cx);
        true
    }

    pub(super) fn move_branch_picker_highlight(
        &mut self,
        key: &str,
        actions: &[BranchPickerAction],
        cx: &mut Context<Self>,
    ) {
        if self.branch_picker_mode != BranchPickerMode::Browse || actions.is_empty() {
            return;
        }
        let current = self
            .branch_picker_highlight
            .filter(|index| *index < actions.len());
        let next = match (key, current) {
            ("up", Some(0)) => actions.len() - 1,
            ("up", Some(index)) => index - 1,
            ("up", None) => actions.len() - 1,
            (_, Some(index)) => (index + 1) % actions.len(),
            (_, None) => 0,
        };
        self.branch_picker_highlight = Some(next);
        if let Some(BranchPickerAction::Checkout(branch)) = actions.get(next)
            && let Some(row) = self
                .branch_picker_row_cache
                .borrow()
                .iter()
                .position(|entry| entry.name == *branch)
        {
            self.branch_picker_list_state.scroll_to_reveal_item(row);
        }
        cx.notify();
    }

    /// Apply the keyboard-selected action, returning whether the caller should
    /// dismiss the picker after releasing its `Launcher` update lease.
    pub(super) fn confirm_branch_picker_action(
        &mut self,
        actions: &[BranchPickerAction],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.branch_picker_mode == BranchPickerMode::Create {
            return self.confirm_branch_creation(cx);
        }
        let Some(action) = actions.get(self.branch_picker_highlight.unwrap_or(0)) else {
            return false;
        };
        match action {
            BranchPickerAction::Checkout(branch) => {
                self.choose_workspace_branch(branch.clone(), cx)
            }
            BranchPickerAction::Create => {
                self.begin_branch_creation(window, cx);
                false
            }
        }
    }

    fn start_branch_operation(
        &mut self,
        path: PathBuf,
        operation: BranchOperation,
        cx: &mut Context<Self>,
    ) {
        if self.repository_has_unsaved_files(self.repository_root(&path)) {
            self.show_warning_toast(tr!("repositories.save_first"));
            cx.notify();
            return;
        }
        let root = self.repository_root(&path).to_owned();
        let Some((mutation, workspace)) = self
            .server
            .begin_git_mutation(&root, git_scope::Operation::Checkout)
        else {
            return;
        };
        cx.notify();
        cx.spawn(async move |launcher, cx| {
            let result = cx
                .background_executor()
                .spawn({
                    let path = path.clone();
                    let repository = root.clone();
                    async move {
                        let (branch, create) = match operation {
                            BranchOperation::Checkout(branch) => (branch, false),
                            BranchOperation::Create(branch) => (branch, true),
                        };
                        match workspace.request(
                            launcher_client::WorkspaceOperation::CheckoutBranch {
                                cwd: path,
                                repository: Some(repository),
                                branch,
                                create,
                            },
                        )? {
                            launcher_client::WorkspaceResult::BranchChanged { snapshot } => {
                                Ok(snapshot)
                            }
                            _ => anyhow::bail!("the daemon returned an invalid branch response"),
                        }
                    }
                })
                .await;
            let _ = launcher.update(cx, |launcher, cx| {
                if !launcher.server.finish_git_mutation(&root, mutation) {
                    return;
                }
                // A failed response may still follow a successful switch.
                // Invalidate the original checkout even after a session change.
                launcher.refresh_changed_repository(&path, &root, cx);
                match result {
                    Ok(snapshot) => {
                        let current = snapshot.current.clone();
                        launcher.cache_sidebar_branch_label(&path, snapshot.display_branch());
                        if launcher.selected_workspace_path() == Some(path.as_path()) {
                            launcher.server.git.visible_branch_snapshot =
                                Some((path.clone(), snapshot));
                            if let Some(current) = current
                                && let Some(session) = launcher.selected_session_mut()
                                && let SessionWorkspace::Worktree { branch, .. } =
                                    &mut session.workspace
                            {
                                *branch = current;
                            }
                            launcher.save();
                        }
                    }
                    Err(error) => {
                        let detail = error.to_string();
                        launcher.show_toast(
                            if detail.contains("Git operation already in progress") {
                                tr!("repositories.busy")
                            } else if detail.contains("selected repository") {
                                tr!("repositories.unavailable")
                            } else {
                                tr!("errors.change_branch", error = error)
                            },
                        );
                    }
                }
                if launcher.selected_workspace_path().is_some_and(|current| {
                    current == path || current.starts_with(&root) || root.starts_with(current)
                }) {
                    launcher.reload_clean_right_panel_file_editors(cx);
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
    fn a_restored_plan_checks_the_checkout_before_its_first_send() {
        let plan = SessionWorkspace::NewWorktree {
            base_branch: Some("stable".into()),
        };
        for cached in [None, Some(&Err("offline".to_owned()))] {
            let pending = || SubmissionWorkspace::new(&plan, false, cached);
            assert_eq!(pending().workspace, plan);
            assert_eq!(pending().resolve(|| Ok(true)).unwrap(), plan);
            assert_eq!(
                pending().resolve(|| Ok(false)).unwrap(),
                SessionWorkspace::Local
            );
            assert!(pending().resolve(|| anyhow::bail!("timeout")).is_err());
        }
    }

    #[test]
    fn known_checkouts_and_regular_tasks_need_no_extra_inspection() {
        let plan = SessionWorkspace::NewWorktree { base_branch: None };
        let existing = SessionWorkspace::Worktree {
            path: "/trees/task".into(),
            branch: "task".into(),
        };
        let snapshot = BranchSnapshot {
            repository: "/project".into(),
            current: Some("main".into()),
            detached_head: None,
            default_branch: Some("main".into()),
            branches: Vec::new(),
            additions: 0,
            deletions: 0,
        };
        let no_probe = || panic!("unnecessary checkout inspection");
        let known = SubmissionWorkspace::new(&plan, false, Some(&Ok(Some(snapshot))));
        assert_eq!(known.resolve(no_probe).unwrap(), plan);
        for (projectless, inspection) in [(true, None), (false, Some(&Ok(None)))] {
            let unavailable = SubmissionWorkspace::new(&plan, projectless, inspection);
            assert_eq!(
                unavailable.resolve(no_probe).unwrap(),
                SessionWorkspace::Local
            );
        }
        for workspace in [&SessionWorkspace::Local, &existing] {
            for inspection in [None, Some(&Ok(None))] {
                let regular = SubmissionWorkspace::new(workspace, false, inspection);
                assert_eq!(&regular.resolve(no_probe).unwrap(), workspace);
            }
        }
    }
}
