use super::*;

enum BranchOperation {
    Checkout(String),
    Create(String),
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct BranchPickerTarget {
    pub(super) server: launcher_client::profiles::ServerKey,
    pub(super) session_id: Option<Uuid>,
    pub(super) workspace: PathBuf,
    pub(super) repository: PathBuf,
    pub(super) planned: bool,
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
            session_id: Some(session.id),
            workspace: path.clone(),
            repository: snapshot.repository.clone(),
            planned: matches!(session.workspace, SessionWorkspace::NewWorktree { .. }),
        })
    }

    pub(super) fn branch_picker_target_for_repository(
        &self,
        repository: PathBuf,
    ) -> Option<BranchPickerTarget> {
        let workspace = self
            .selected_workspace_path()
            .or_else(|| self.selected_project().map(|project| project.path.as_path()))?
            .to_path_buf();
        Some(BranchPickerTarget {
            server: self.server.key(),
            session_id: self.server.state.selected_session,
            workspace,
            repository,
            planned: false,
        })
    }

    fn branch_picker_current(&self) -> bool {
        let Some(target) = self.branch_picker_target.as_ref() else {
            return false;
        };
        if self.server.key() != target.server
            || self.server.state.selected_session != target.session_id
            || self.repository_busy(&target.repository)
        {
            return false;
        }
        let current_workspace = self
            .selected_workspace_path()
            .or_else(|| self.selected_project().map(|project| project.path.as_path()));
        if current_workspace != Some(target.workspace.as_path()) {
            return false;
        }
        if target.planned {
            return self.current_branch_picker_target().as_ref() == Some(target)
                && self
                    .selected_session()
                    .is_some_and(|session| !session.is_busy())
                && !target
                    .session_id
                    .is_some_and(|id| self.server.promptless_runtime_starts.contains(&id));
        }
        let workspace_checkout = target.workspace.starts_with(&target.repository);
        if workspace_checkout
            && (self
                .selected_session()
                .is_some_and(|session| session.is_busy())
                || target
                    .session_id
                    .is_some_and(|id| self.server.promptless_runtime_starts.contains(&id)))
        {
            return false;
        }
        self.has_review_repository(&target.repository)
            || self.repository_root(&target.workspace) == target.repository.as_path()
    }

    pub(super) fn sync_branch_picker_rows(
        &self,
        rows: &[crate::git_branch::BranchEntry],
        row_height: Pixels,
    ) {
        let mut cached = self.branch_picker_row_cache.borrow_mut();
        if cached.0 == row_height
            && cached.1.as_slice() == rows
            && self.branch_picker_list_state.item_count() == rows.len()
        {
            return;
        }
        *cached = (row_height, rows.to_vec());
        self.branch_picker_list_state
            .reset_with_uniform_height(rows.len(), row_height);
    }

    /// Read a repository's cached Git branches, starting one background fetch
    /// on a miss. Returns `(snapshot, loading)` so a nested repo's branch
    /// picker can show a stale list or loading spinner without blocking render.
    pub(super) fn branch_snapshot_for_repository(
        &mut self,
        root: &std::path::Path,
        cx: &mut Context<Self>,
    ) -> (Option<BranchSnapshot>, bool) {
        if self.selected_workspace_path() == Some(root) {
            let snapshot = self.branch_snapshot_for_workspace(root, cx);
            let loading = self
                .server
                .git
                .branch_snapshots
                .is_loading(&root.to_path_buf());
            return (snapshot, loading);
        }
        let root_buf = root.to_path_buf();
        let fallback = self
            .server
            .git
            .visible_branch_snapshot
            .as_ref()
            .filter(|(_, snapshot)| snapshot.repository == root_buf)
            .map(|(_, snapshot)| snapshot.clone())
            .or_else(|| {
                self.server
                    .git
                    .visible_repository_branch_snapshot
                    .as_ref()
                    .filter(|(path, _)| path == &root_buf)
                    .map(|(_, snapshot)| snapshot.clone())
            });

        let git = &mut self.server.git;
        match git
            .branch_requests
            .read(&mut git.branch_snapshots, &root_buf)
        {
            Query::Ready(result) => match result.as_ref() {
                Ok(Some(snapshot)) => {
                    let snapshot = snapshot.clone();
                    self.server.git.visible_repository_branch_snapshot =
                        Some((root_buf, snapshot.clone()));
                    (Some(snapshot), false)
                }
                Ok(None) => {
                    if self
                        .server
                        .git
                        .visible_repository_branch_snapshot
                        .as_ref()
                        .is_some_and(|(path, _)| path == &root_buf)
                    {
                        self.server.git.visible_repository_branch_snapshot = None;
                    }
                    (None, false)
                }
                Err(_) => (fallback, false),
            },
            Query::Pending => (fallback, true),
            Query::Missing(token) => {
                let fetch_path = root_buf.clone();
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
                        if let Ok(Some(snapshot)) = result {
                            launcher.server.git.visible_repository_branch_snapshot =
                                Some((fetch_path, snapshot));
                        }
                        cx.notify();
                    });
                })
                .detach();
                (fallback, true)
            }
        }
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
        let Some(target) = self.branch_picker_target.clone() else {
            return false;
        };
        if !self.branch_picker_current() {
            return false;
        }
        if target.planned {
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

        let current_branch = self
            .server
            .git
            .repositories
            .checkout_branch(&target.workspace, &target.repository)
            .or_else(|| {
                self.server
                    .git
                    .visible_repository_branch_snapshot
                    .as_ref()
                    .filter(|(path, _)| path == &target.repository)
                    .and_then(|(_, snapshot)| snapshot.current.as_deref())
            })
            .or_else(|| {
                self.server
                    .git
                    .visible_branch_snapshot
                    .as_ref()
                    .filter(|(_, snapshot)| snapshot.repository == target.repository)
                    .and_then(|(_, snapshot)| snapshot.current.as_deref())
            });
        if current_branch == Some(branch.as_str()) {
            return true;
        }
        self.start_branch_operation(
            target.workspace,
            target.repository,
            BranchOperation::Checkout(branch),
            cx,
        );
        true
    }

    pub(super) fn begin_branch_creation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.branch_picker_current()
            || self
                .branch_picker_target
                .as_ref()
                .is_none_or(|target| target.planned)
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
        let Some(target) = self.branch_picker_target.clone() else {
            return false;
        };
        if self.branch_picker_mode != BranchPickerMode::Create
            || !self.branch_picker_current()
            || target.planned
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
        self.start_branch_operation(
            target.workspace,
            target.repository,
            BranchOperation::Create(branch),
            cx,
        );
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
                .1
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
        root: PathBuf,
        operation: BranchOperation,
        cx: &mut Context<Self>,
    ) {
        if self.repository_has_unsaved_files(&root) {
            self.show_warning_toast(tr!("repositories.save_first"));
            cx.notify();
            return;
        }
        let Some((mutation, workspace)) = self
            .server
            .begin_git_mutation(&root, git_scope::Operation::Checkout)
        else {
            return;
        };
        let is_workspace_checkout = path.starts_with(&root);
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
                        launcher.server.git.visible_repository_branch_snapshot =
                            Some((root.clone(), snapshot.clone()));
                        if is_workspace_checkout {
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

    /// Render the detailed branch picker panel shared by the Git repository
    /// cards (`Greeting`, `Overview`, `ComposerPopover`) and the planned
    /// worktree base-branch picker.
    pub(super) fn render_branch_picker_panel(
        &mut self,
        repository: &Path,
        selected_branch: &str,
        planned_worktree: bool,
        popover: &ContextMenuHandle,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::current(cx);
        let weak = cx.entity().downgrade();
        let search = self.branch_search.clone();
        let create_input = self.branch_create_input.clone();
        let (snapshot, loading) = self.branch_snapshot_for_repository(repository, cx);
        let normalized_query = search.read(cx).content().trim().to_ascii_lowercase();
        let branches = snapshot
            .as_ref()
            .map(|snapshot| snapshot.branches.as_slice())
            .unwrap_or(&[]);
        let mode = self.branch_picker_mode;
        let visible_branches = Rc::new(if mode == BranchPickerMode::Browse {
            super::composer::visible_branch_entries(branches, selected_branch, &normalized_query)
        } else {
            Vec::new()
        });
        let allow_create = !planned_worktree;
        let actions = Rc::new(
            visible_branches
                .iter()
                .filter(|branch| planned_worktree || !branch.checked_out_elsewhere)
                .map(|branch| BranchPickerAction::Checkout(branch.name.clone()))
                .chain(allow_create.then_some(BranchPickerAction::Create))
                .collect::<Vec<_>>(),
        );
        let highlight = self
            .branch_picker_highlight
            .filter(|index| *index < actions.len());
        let row_height = sp(BRANCH_PICKER_ROW_HEIGHT)
            .to_pixels(window.rem_size())
            .ceil();
        if mode == BranchPickerMode::Browse {
            self.sync_branch_picker_rows(&visible_branches, row_height);
        }
        let branch_list = self.branch_picker_list_state.clone();
        let branch_scrollbar = self.branch_picker_scrollbar.clone();
        let selected_branch = selected_branch.to_owned();
        let popover = popover.clone();
        let now_unix = unix_time();

        let next_actions = actions.clone();
        let previous_actions = actions.clone();
        let confirm_actions = actions.clone();
        let dismiss_weak = weak.clone();
        let next_weak = weak.clone();
        let previous_weak = weak.clone();
        let confirm_weak = weak.clone();
        let confirm_popover = popover.clone();

        let body = if mode == BranchPickerMode::Create {
            div()
                .w_full()
                .p(px(14.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .text_size(tokens::font::body())
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child(icon("icons/plus.svg", 14.0, theme.text_secondary))
                        .child(tr!("branches.create_and_checkout")),
                )
                .child(
                    div()
                        .mt(px(12.0))
                        .h(px(36.0))
                        .px(px(10.0))
                        .rounded(tokens::radius::sm())
                        .border_1()
                        .border_color(theme.border_strong)
                        .bg(theme.surface)
                        .flex()
                        .items_center()
                        .child(div().flex_1().min_w_0().child(create_input)),
                )
                .child(
                    div()
                        .mt(px(9.0))
                        .text_size(tokens::font::subhead())
                        .text_color(theme.text_tertiary)
                        .child(tr!("branches.create_hint")),
                )
                .into_any_element()
        } else {
            let rows = if loading && snapshot.is_none() {
                div()
                    .h(px(72.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(sp(8.0))
                    .text_size(tokens::font::subhead())
                    .text_color(theme.text_tertiary)
                    .child(spinner(14.0, theme.text_tertiary))
                    .child(tr!("common.loading"))
                    .into_any_element()
            } else if visible_branches.is_empty() {
                gpui_component::empty::Empty::new()
                    .h(px(64.0))
                    .p_0()
                    .flex_none()
                    .text_size(tokens::font::subhead())
                    .text_color(theme.text_ghost)
                    .child(tr!("branches.none_found"))
                    .into_any_element()
            } else {
                let list_branches = visible_branches.clone();
                let list_actions = actions.clone();
                let list_selected_branch = selected_branch.clone();
                let list_weak = weak.clone();
                let list_popover = popover.clone();
                let height = (visible_branches.len() as f32 * f32::from(row_height)).min(300.0);
                div()
                    .id("branch-picker-list")
                    .role(gpui::Role::ListBox)
                    .aria_label(tr!("branches.title"))
                    .relative()
                    .w_full()
                    .h(px(height))
                    .flex_none()
                    .px(px(4.0))
                    .child(
                        list(branch_list.clone(), move |index, _window, _cx| {
                            let Some(branch) = list_branches.get(index) else {
                                return div().into_any_element();
                            };
                            let selected = branch.name == list_selected_branch;
                            let disabled = branch.checked_out_elsewhere && !planned_worktree;
                            let highlighted = highlight
                                .and_then(|idx| list_actions.get(idx))
                                .is_some_and(|action| {
                                    matches!(
                                        action,
                                        BranchPickerAction::Checkout(name) if name == &branch.name
                                    )
                                });
                            let primary_color = if disabled {
                                theme.text_ghost
                            } else {
                                theme.text
                            };
                            let meta_color = if disabled {
                                theme.text_ghost
                            } else {
                                theme.text_tertiary
                            };
                            let updated_label = branch
                                .updated_at
                                .and_then(|ts| format_branch_updated_at(ts, now_unix));
                            let tooltip_text =
                                branch_row_tooltip(branch, disabled, updated_label.as_deref());
                            let has_meta = branch.author.is_some()
                                || updated_label.is_some()
                                || disabled;

                            let mut meta_row = div()
                                .min_w_0()
                                .w_full()
                                .flex()
                                .items_center()
                                .gap(sp(5.0))
                                .text_size(tokens::font::caption())
                                .line_height(tokens::font::caption_line())
                                .text_color(meta_color);
                            let mut has_prev_meta = false;
                            if let Some(author) = branch.author.as_deref() {
                                meta_row = meta_row.child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .child(SharedString::from(author.to_owned())),
                                );
                                has_prev_meta = true;
                            }
                            if let Some(updated) = updated_label {
                                if has_prev_meta {
                                    meta_row = meta_row.child(div().flex_none().child("·"));
                                }
                                meta_row = meta_row.child(
                                    div()
                                        .flex_none()
                                        .child(SharedString::from(updated)),
                                );
                                has_prev_meta = true;
                            }
                            if disabled {
                                if has_prev_meta {
                                    meta_row = meta_row.child(div().flex_none().child("·"));
                                }
                                meta_row = meta_row.child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .child(tr!("branches.checked_out_elsewhere")),
                                );
                            }

                            let row = div()
                                .id(SharedString::from(format!("branch-row-{}", branch.name)))
                                .role(gpui::Role::ListBoxOption)
                                .aria_label(tooltip_text.clone())
                                .aria_selected(selected)
                                .when(highlighted, |row| row.aria_active_descendant())
                                .w_full()
                                .h(row_height)
                                .px(px(8.0))
                                .rounded(tokens::radius::sm())
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .tooltip(Tooltip::text(tooltip_text))
                                .when(disabled, |element| element.cursor_default())
                                .when(selected && !highlighted, |element| {
                                    element.bg(theme.overlay)
                                })
                                .when(highlighted, |element| element.bg(theme.overlay_strong))
                                .when(!disabled, |element| {
                                    element
                                        .cursor_pointer()
                                        .hover(|element| element.bg(theme.overlay_strong))
                                        .active(|element| element.opacity(0.85))
                                })
                                .child(icon(
                                    "icons/git-branch.svg",
                                    13.0,
                                    if selected {
                                        theme.text
                                    } else {
                                        meta_color
                                    },
                                ))
                                .child(
                                    div()
                                        .min_w_0()
                                        .flex_1()
                                        .flex()
                                        .flex_col()
                                        .justify_center()
                                        .gap(px(2.0))
                                        .child(
                                            div()
                                                .min_w_0()
                                                .w_full()
                                                .flex()
                                                .items_center()
                                                .gap(sp(6.0))
                                                .child(
                                                    div()
                                                        .min_w_0()
                                                        .flex_1()
                                                        .truncate()
                                                        .text_size(tokens::font::subhead())
                                                        .line_height(tokens::font::subhead_line())
                                                        .font_weight(if selected {
                                                            FontWeight::SEMIBOLD
                                                        } else {
                                                            FontWeight::MEDIUM
                                                        })
                                                        .text_color(primary_color)
                                                        .child(SharedString::from(
                                                            branch.name.clone(),
                                                        )),
                                                )
                                                .when_some(
                                                    branch.commit_id.as_ref(),
                                                    |el, commit_id| {
                                                        el.child(
                                                            div()
                                                                .flex_none()
                                                                .px(px(5.0))
                                                                .py(px(1.0))
                                                                .rounded(tokens::radius::xs())
                                                                .bg(theme.overlay)
                                                                .font_family(
                                                                    crate::md::render::MONO_FAMILY,
                                                                )
                                                                .text_size(tokens::font::caption())
                                                                .line_height(
                                                                    tokens::font::caption_line(),
                                                                )
                                                                .text_color(if disabled {
                                                                    theme.text_ghost
                                                                } else {
                                                                    theme.text_secondary
                                                                })
                                                                .child(SharedString::from(
                                                                    commit_id.clone(),
                                                                )),
                                                        )
                                                    },
                                                )
                                                .when(selected, |element| {
                                                    element.child(icon(
                                                        "icons/check.svg",
                                                        12.0,
                                                        theme.text_secondary,
                                                    ))
                                                }),
                                        )
                                        .when(has_meta, |el| el.child(meta_row)),
                                );
                            if disabled {
                                row.into_any_element()
                            } else {
                                let branch_name = branch.name.clone();
                                let select_weak = list_weak.clone();
                                let select_popover = list_popover.clone();
                                row.on_click(move |_, window, cx| {
                                    let should_close = select_weak
                                        .update(cx, |this, cx| {
                                            this.choose_workspace_branch(branch_name.clone(), cx)
                                        })
                                        .unwrap_or(false);
                                    if should_close {
                                        select_popover.close(window, cx);
                                        window.refresh();
                                    }
                                })
                                .into_any_element()
                            }
                        })
                        .size_full(),
                    )
                    .child(scrollbar::vertical(&branch_list, &branch_scrollbar))
                    .into_any_element()
            };

            let create_row = allow_create.then(|| {
                let create_weak = weak.clone();
                button(
                    "create-workspace-branch",
                    ButtonVariant::Ghost,
                    ButtonSize::Sm,
                    false,
                    &theme,
                )
                .accessibility_label(tr!("branches.create_and_checkout_ellipsis"))
                .tab_stop(false)
                .mx(px(4.0))
                .h(sp(28.0))
                .px(px(8.0))
                .when(
                    highlight.and_then(|index| actions.get(index))
                        == Some(&BranchPickerAction::Create),
                    |element| element.bg(theme.overlay_strong),
                )
                .child(icon("icons/plus.svg", 12.0, theme.text_secondary))
                .child(
                    div()
                        .text_size(tokens::font::subhead())
                        .line_height(sp(15.0))
                        .text_color(theme.text)
                        .child(tr!("branches.create_and_checkout_ellipsis")),
                )
                .child(div().flex_1())
                .on_click(move |_, window, cx| {
                    let _ = create_weak.update(cx, |this, cx| {
                        this.begin_branch_creation(window, cx);
                    });
                })
            });

            div()
                .w_full()
                .flex()
                .flex_col()
                .child(
                    div()
                        .h(px(52.0))
                        .px(px(12.0))
                        .pt(px(10.0))
                        .pb(px(8.0))
                        .flex_none()
                        .flex()
                        .items_center()
                        .child(
                            div()
                                .w_full()
                                .h(tokens::size::control_lg())
                                .px(px(10.0))
                                .rounded(tokens::radius::md())
                                .bg(theme.inset)
                                .border_1()
                                .border_color(theme.border)
                                .flex()
                                .items_center()
                                .gap(tokens::space::sm())
                                .child(icon(
                                    "icons/search.svg",
                                    tokens::size::ICON_MD,
                                    theme.text_tertiary,
                                ))
                                .child(div().flex_1().min_w_0().child(search)),
                        ),
                )
                .child(
                    div()
                        .px(px(14.0))
                        .pt(px(2.0))
                        .pb(px(6.0))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(sp(6.0))
                        .text_size(tokens::font::caption())
                        .line_height(tokens::font::caption_line())
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.text_tertiary)
                        .child(tr!("branches.title"))
                        .when(loading && snapshot.is_some(), |el| {
                            el.child(spinner(11.0, theme.text_tertiary))
                        }),
                )
                .child(rows)
                .when_some(create_row, |element, create_row| {
                    element
                        .child(h_divider(theme.border).mx(px(6.0)).my(px(4.0)))
                        .child(create_row)
                        .child(div().h(px(4.0)))
                })
                .into_any_element()
        };

        let width = (f32::from(window.viewport_size().width) - 24.0).clamp(280.0, 410.0);
        div()
            .w(px(width))
            .max_h(px(440.0))
            .rounded(tokens::radius::lg())
            .overflow_hidden()
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.raised)
            .flex()
            .flex_col()
            .on_action(move |_: &SelectNextEntry, _, cx| {
                let _ = next_weak.update(cx, |this, cx| {
                    this.move_branch_picker_highlight("down", &next_actions, cx);
                });
            })
            .on_action(move |_: &SelectPreviousEntry, _, cx| {
                let _ = previous_weak.update(cx, |this, cx| {
                    this.move_branch_picker_highlight("up", &previous_actions, cx);
                });
            })
            .on_action(move |_: &ConfirmEntry, window, cx| {
                let should_close = confirm_weak
                    .update(cx, |this, cx| {
                        this.confirm_branch_picker_action(&confirm_actions, window, cx)
                    })
                    .unwrap_or(false);
                if should_close {
                    confirm_popover.close(window, cx);
                    window.refresh();
                }
            })
            .on_action(move |_: &DismissMenu, window, cx| {
                let handled = dismiss_weak
                    .update(cx, |this, cx| {
                        if this.branch_picker_mode == BranchPickerMode::Create {
                            this.cancel_branch_creation(window, cx);
                            return true;
                        }
                        false
                    })
                    .unwrap_or(false);
                if !handled {
                    cx.propagate();
                }
            })
            .child(body)
            .into_any_element()
    }
}

fn format_branch_updated_at(updated_at: i64, now_unix: u64) -> Option<String> {
    let timestamp = u64::try_from(updated_at).ok()?;
    let age = now_unix.saturating_sub(timestamp);
    if age < 7 * 86_400 {
        Some(sidebar::format_time_ago(age))
    } else {
        let formatted = components::format_message_time(timestamp);
        (!formatted.is_empty()).then_some(formatted)
    }
}

fn format_branch_exact_time(updated_at: i64) -> Option<String> {
    DateTime::<Utc>::from_timestamp(updated_at, 0)
        .map(|dt| dt.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string())
}

fn branch_row_tooltip(
    branch: &crate::git_branch::BranchEntry,
    disabled: bool,
    updated_fallback: Option<&str>,
) -> String {
    let mut parts = vec![branch.name.clone()];
    if let Some(commit_id) = branch.commit_id.as_deref() {
        parts.push(commit_id.to_owned());
    }
    if let Some(author) = branch.author.as_deref() {
        parts.push(author.to_owned());
    }
    if let Some(exact) = branch
        .updated_at
        .and_then(format_branch_exact_time)
        .or_else(|| updated_fallback.map(str::to_owned))
    {
        parts.push(exact);
    }
    if disabled {
        parts.push(tr!("branches.checked_out_elsewhere"));
    }
    parts.join(" · ")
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
