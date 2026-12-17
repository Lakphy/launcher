use super::*;

enum BranchOperation {
    Checkout(String),
    Create(String),
}

#[derive(PartialEq, Eq)]
pub(super) struct BranchPickerTarget {
    session_id: Uuid,
    workspace: PathBuf,
    repository: PathBuf,
    planned: bool,
}

impl Launcher {
    pub(super) fn current_branch_picker_target(&self) -> Option<BranchPickerTarget> {
        let session = self.selected_session()?;
        let workspace = self.workspace_path_for_session(session)?;
        let (path, snapshot) = self.visible_branch_snapshot.as_ref()?;
        (path == workspace).then(|| BranchPickerTarget {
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
            && !self.promptless_runtime_starts.contains(&target.session_id)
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
            .visible_branch_snapshot
            .as_ref()
            .filter(|(path, _)| path == &workspace_path)
            .map(|(_, snapshot)| snapshot.clone());

        match self
            .branch_requests
            .read(&mut self.branch_snapshots, &workspace_path)
        {
            Query::Ready(result) => match result.as_ref() {
                Ok(Some(snapshot)) => {
                    let snapshot = snapshot.clone();
                    self.cache_sidebar_branch_label(&workspace_path, snapshot.display_branch());
                    self.visible_branch_snapshot = Some((workspace_path, snapshot.clone()));
                    Some(snapshot)
                }
                Ok(None) => {
                    self.cache_sidebar_branch_label(&workspace_path, None);
                    if self
                        .visible_branch_snapshot
                        .as_ref()
                        .is_some_and(|(path, _)| path == &workspace_path)
                    {
                        self.visible_branch_snapshot = None;
                    }
                    None
                }
                Err(_) => fallback,
            },
            Query::Pending => fallback,
            Query::Missing(token) => {
                let fetch_path = workspace_path.clone();
                let daemon = self.daemon.clone();
                cx.spawn(async move |launcher, cx| {
                    let result = cx
                        .background_executor()
                        .spawn({
                            let fetch_path = fetch_path.clone();
                            async move {
                                let workspace =
                                    launcher_client::WorkspaceClient::new(daemon.client());
                                match workspace.request(
                                    launcher_client::WorkspaceOperation::InspectBranches {
                                        cwd: fetch_path,
                                        recursive: None,
                                    },
                                ) {
                                    Ok(launcher_client::WorkspaceResult::Branches { snapshot }) => {
                                        Ok(snapshot)
                                    }
                                    Ok(_) => {
                                        Err("the daemon returned an invalid branch response"
                                            .to_owned())
                                    }
                                    Err(error) => Err(error.to_string()),
                                }
                            }
                        })
                        .await;
                    let _ = launcher.update(cx, |launcher, cx| {
                        if launcher.branch_requests.finish(&token).is_some() {
                            // Retry the current footer on the next frame, even
                            // when the invalidated response below is rejected.
                            cx.notify();
                        }
                        if !launcher.branch_snapshots.fulfill(token, result.clone()) {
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
                                    launcher.visible_branch_snapshot = Some((fetch_path, snapshot));
                                    if persisted_branch_changed {
                                        launcher.save();
                                    }
                                }
                                Ok(None) => launcher.visible_branch_snapshot = None,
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
            self.visible_branch_snapshot = None;
            return None;
        };
        self.branch_snapshots.invalidate(&path);
        cx.notify();
        Some(path)
    }

    pub(super) fn refresh_selected_branch_snapshot(&mut self, cx: &mut Context<Self>) {
        if let Some(path) = self.invalidate_selected_branch(cx) {
            self.repository_card.invalidate(&path);
        }
    }

    /// Batch the footer and the open panel's recursive overview together.
    /// Each footer read also counts changed lines and walks untracked files.
    /// An explicit refresh or turn completion cancels the delayed refresh.
    pub(super) fn refresh_after_workspace_activity(&mut self, cx: &mut Context<Self>) {
        if self.repository_card.activity_refresh.is_some()
            || self.selected_project().is_none_or(Project::is_projectless)
        {
            return;
        }
        let Some(path) = self.selected_workspace_path().map(Path::to_owned) else {
            return;
        };
        self.repository_card.activity_refresh = Some(cx.spawn(async move |launcher, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                // Let a slow scan publish before requesting a follow-up. A
                // steady stream of commands must not starve the first result.
                if !launcher
                    .read_with(cx, |this, _| {
                        this.selected_workspace_path() == Some(path.as_path())
                            && (this.branch_snapshots.is_loading(&path)
                                || (this.right_panel_visible
                                    && this.repository_card.is_loading(&path)))
                    })
                    .unwrap_or(false)
                {
                    break;
                }
            }
            let _ = launcher.update(cx, |this, cx| {
                // Explicit invalidation cancels queued timers. Detach this
                // timer before invalidating from within its own callback.
                if let Some(task) = this.repository_card.activity_refresh.take() {
                    task.detach();
                }
                if this.selected_workspace_path() == Some(path.as_path()) {
                    this.invalidate_selected_branch(cx);
                    if this.right_panel_visible {
                        this.repository_card.invalidate(&path);
                    }
                }
            });
        }));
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
        window.on_next_frame(move |window, _| {
            window.on_next_frame(move |window, cx| window.focus(&focus, cx));
        });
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
        window.on_next_frame(move |window, _| {
            window.on_next_frame(move |window, cx| window.focus(&focus, cx));
        });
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
        let Some(root) = self.reserve_checkout(&path) else {
            return;
        };
        cx.notify();
        let workspace = launcher_client::WorkspaceClient::new(self.daemon.client());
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
                launcher.release_checkout(&root);
                // A failed response may still follow a successful switch.
                // Invalidate the original checkout even after a session change.
                launcher.refresh_changed_repository(&path, &root, cx);
                match result {
                    Ok(snapshot) => {
                        let current = snapshot.current.clone();
                        launcher.cache_sidebar_branch_label(&path, snapshot.display_branch());
                        if launcher.selected_workspace_path() == Some(path.as_path()) {
                            launcher.visible_branch_snapshot = Some((path.clone(), snapshot));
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
