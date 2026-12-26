//! Modal Git commit/push flow opened from a repository, the composer, or review.
//!
//! Git inspection, mutation, and one-shot agent CLI generation all run on the
//! background executor. UI surfaces only paint the cached state below.

use gpui::actions;
use launcher_client::{WorkspaceClient, WorkspaceOperation, WorkspaceResult};

use super::*;
use crate::git_commit::Snapshot as CommitSnapshot;
use crate::platform::key_binding;

actions!(
    launcher_commit_dialog,
    [ConfirmCommitDialog, DismissCommitDialog]
);

const DIALOG_CONTEXT: &str = "CommitDialog";
const DIALOG_INPUT_CONTEXT: &str = "CommitDialog > TextInput";

pub fn init(cx: &mut App) {
    cx.bind_keys([
        key_binding(
            "secondary-enter",
            ConfirmCommitDialog,
            Some(DIALOG_INPUT_CONTEXT),
            cx,
        ),
        key_binding(
            "secondary-enter",
            ConfirmCommitDialog,
            Some(DIALOG_CONTEXT),
            cx,
        ),
        key_binding("escape", DismissCommitDialog, Some(DIALOG_CONTEXT), cx),
    ]);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CommitAction {
    Commit,
    CommitAndPush,
    Push,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CommitPending {
    Generating(CommitAction),
    Git(CommitAction),
}

/// Capture both paths at open time. A delayed generation or retry must never
/// resolve its destination from whichever tab is selected when it finishes.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CommitTarget {
    workspace: PathBuf,
    repository: Option<PathBuf>,
}

impl CommitTarget {
    fn root(&self) -> &Path {
        self.repository.as_deref().unwrap_or(&self.workspace)
    }

    fn label(&self) -> Option<String> {
        self.repository
            .as_deref()
            .map(|root| self.checkout_label(root))
    }

    fn checkout_label(&self, root: &Path) -> String {
        let label = root
            .strip_prefix(&self.workspace)
            .ok()
            .filter(|path| !path.as_os_str().is_empty())
            .map(Path::as_os_str)
            .or_else(|| root.file_name())
            .unwrap_or(root.as_os_str());
        label.to_string_lossy().into_owned()
    }

    fn inspect(&self) -> WorkspaceOperation {
        WorkspaceOperation::InspectCommit {
            cwd: self.workspace.clone(),
            repository: self.repository.clone(),
        }
    }

    fn generate(
        &self,
        include_unstaged: bool,
        invocation: crate::git_commit::AgentInvocation,
    ) -> WorkspaceOperation {
        WorkspaceOperation::GenerateCommitMessage {
            cwd: self.workspace.clone(),
            repository: self.repository.clone(),
            include_unstaged: self.repository.is_none() && include_unstaged,
            invocation,
        }
    }

    fn read_snapshot(&self, client: &WorkspaceClient) -> anyhow::Result<CommitSnapshot> {
        match client.request(self.inspect())? {
            WorkspaceResult::CommitSnapshot { snapshot } => Ok(snapshot),
            _ => anyhow::bail!("the daemon returned an invalid Git response"),
        }
    }

    fn operation(
        &self,
        action: CommitAction,
        message: String,
        include_unstaged: bool,
        expected_revision: Option<String>,
    ) -> WorkspaceOperation {
        let cwd = self.workspace.clone();
        let push = action == CommitAction::CommitAndPush;
        match (&self.repository, action) {
            (Some(repository), CommitAction::Push) => WorkspaceOperation::ReviewPush {
                cwd,
                repository: repository.clone(),
                expected_revision,
            },
            (Some(repository), _) => WorkspaceOperation::ReviewCommit {
                cwd,
                repository: repository.clone(),
                message,
                push,
                expected_revision,
            },
            (None, CommitAction::Push) => WorkspaceOperation::Push {
                cwd,
                expected_revision,
            },
            (None, _) => WorkspaceOperation::Commit {
                cwd,
                message,
                include_unstaged,
                push,
                expected_revision,
            },
        }
    }
}

fn same_publish_target(original: &CommitSnapshot, current: &CommitSnapshot) -> bool {
    original.branch == current.branch && original.push_destination == current.push_destination
}

fn has_push_target(snapshot: &CommitSnapshot, review: bool) -> bool {
    snapshot.push_destination.is_some() || (!review && snapshot.revision.is_none())
}

// Recheck the displayed totals after generation. The daemon verifies the
// confirmed index, publication target and scoped working files under its write lock.
fn confirmation_error(
    original: &CommitSnapshot,
    current: &CommitSnapshot,
    action: CommitAction,
    include_unstaged: bool,
) -> Option<&'static str> {
    if !same_publish_target(original, current)
        || (original.revision.is_some() && original.revision != current.revision)
    {
        return Some("Git target changed since inspection");
    }
    if action == CommitAction::Push {
        return (!current.can_push).then_some("Git push unavailable");
    }
    let changed = original.has_staged != current.has_staged
        || original.staged_additions != current.staged_additions
        || original.staged_deletions != current.staged_deletions
        || (include_unstaged
            && (original.has_unstaged != current.has_unstaged
                || original.additions != current.additions
                || original.deletions != current.deletions));
    changed.then_some("Git changes changed since inspection")
}

struct CommitFailure {
    message: String,
    committed: bool,
    snapshot: CommitSnapshot,
}

fn commit_failure(
    action: CommitAction,
    detail: &str,
    original: &CommitSnapshot,
    refreshed: Option<CommitSnapshot>,
) -> CommitFailure {
    let committed = action == CommitAction::CommitAndPush
        && detail.contains("commit succeeded but push failed");
    let moved = detail.contains("Git target changed since inspection")
        || refreshed
            .as_ref()
            .is_some_and(|snapshot| !same_publish_target(original, snapshot));
    let changed = detail.contains("Git changes changed since inspection");
    let message = if moved && committed {
        format!(
            "{} {}",
            tr!("commit.push_failed_after_commit"),
            tr!("commit.target_changed")
        )
    } else if moved {
        tr!("commit.target_changed")
    } else if changed {
        tr!("commit.changes_changed")
    } else if detail.contains("Git push unavailable") {
        tr!("commit.push_unavailable")
    } else if committed {
        tr!("commit.push_failed_after_commit")
    } else if detail.contains("Git operation already in progress") {
        tr!("repositories.busy")
    } else if detail.contains("there are no staged changes") {
        tr!("commit.stage_first")
    } else if detail.contains("selected repository") {
        tr!("repositories.unavailable")
    } else if detail.contains("timed out") {
        tr!("repositories.timeout")
    } else if action == CommitAction::Push {
        tr!("commit.push_failed")
    } else {
        tr!("commit.commit_failed")
    };
    // Never leave buttons enabled from the pre-write snapshot when a refresh
    // failed, or silently substitute a different checkout for a retry.
    let snapshot = refreshed
        .filter(|_| !moved)
        .unwrap_or_else(|| CommitSnapshot {
            branch: original.branch.clone(),
            ..Default::default()
        });
    CommitFailure {
        message,
        committed,
        snapshot,
    }
}

pub(super) struct CommitOperationState {
    id: Uuid,
    target: CommitTarget,
    pub(super) lock_root: PathBuf,
    pending: CommitPending,
}

impl CommitOperationState {
    fn status_label(&self) -> String {
        commit_pending_status_label(self.pending)
    }
}

fn commit_pending_status_label(pending: CommitPending) -> String {
    match pending {
        CommitPending::Generating(_) => tr!("commit.generating_message"),
        CommitPending::Git(CommitAction::Commit) => tr!("commit.committing"),
        CommitPending::Git(CommitAction::CommitAndPush) => {
            tr!("commit.committing_and_pushing")
        }
        CommitPending::Git(CommitAction::Push) => tr!("commit.pushing"),
    }
}

pub(super) struct CommitDialogState {
    source: server::Connection,
    workspace_client: WorkspaceClient,
    id: Uuid,
    /// Background validation may outlive the dialog or its connection.
    lifetime: Option<Arc<()>>,
    target: CommitTarget,
    /// The task may be a subdirectory of the checkout. Capture its actual
    /// root for the header and operation lock without changing the Git cwd.
    checkout: PathBuf,
    invocation: Option<crate::git_commit::AgentInvocation>,
    push_only: bool,
    message: Entity<TextInput>,
    close_focus: FocusHandle,
    include_unstaged: bool,
    snapshot: crate::git_commit::Snapshot,
    snapshot_loading: bool,
    error: Option<String>,
    commit_focus: FocusHandle,
    commit_push_focus: FocusHandle,
    push_focus: FocusHandle,
}

impl CommitDialogState {
    fn can_commit(&self) -> bool {
        !self.push_only
            && !self.snapshot_loading
            && (self.snapshot.has_staged || (self.include_unstaged && self.snapshot.has_unstaged))
    }

    fn can_commit_and_push(&self) -> bool {
        // The new commit may be the first one ahead of the remote.
        self.can_commit() && has_push_target(&self.snapshot, self.target.repository.is_some())
    }

    fn can_push(&self) -> bool {
        (self.target.repository.is_none() || self.push_only)
            && has_push_target(&self.snapshot, self.target.repository.is_some())
            && !self.snapshot_loading
            && self.snapshot.can_push
    }

    fn displayed_counts(&self) -> (u64, u64) {
        if self.include_unstaged {
            (self.snapshot.additions, self.snapshot.deletions)
        } else {
            (
                self.snapshot.staged_additions,
                self.snapshot.staged_deletions,
            )
        }
    }
}

impl Launcher {
    pub(super) fn commit_operation_status_label(&self) -> Option<String> {
        self.server
            .git
            .commit_operation
            .as_ref()
            .map(CommitOperationState::status_label)
    }

    pub(super) fn pending_commit_repository(&self) -> Option<&Path> {
        self.server
            .git
            .commit_operation
            .as_ref()
            .map(|operation| operation.lock_root.as_path())
    }

    /// A plain parent folder has no default commit target. A visible review
    /// can still name the exact child checkout to publish.
    pub(super) fn can_commit_workspace(&self) -> bool {
        if self.right_panel_visible
            && let Some(root) = self.active_review_repository()
        {
            return self.selected_workspace_path().is_some_and(|path| {
                self.server
                    .git
                    .repositories
                    .review_checkout(path, Some(root))
                    .is_some()
            });
        }
        self.workspace_has_checkout()
    }

    pub(super) fn open_commit_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.selected_workspace_path().map(Path::to_owned) else {
            self.show_warning_toast(tr!("commit.no_task"));
            cx.notify();
            return;
        };
        let repository = self
            .right_panel_visible
            .then(|| self.active_review_repository())
            .flatten();
        if !self.can_commit_workspace() {
            self.show_warning_toast(tr!("repositories.unavailable"));
            cx.notify();
            return;
        }
        let target = CommitTarget {
            workspace,
            repository: repository.map(Path::to_owned),
        };
        self.open_commit_target(target, false, window, cx);
    }

    pub(super) fn open_review_commit_dialog(
        &mut self,
        workspace: PathBuf,
        repository: PathBuf,
        push_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_commit_target(
            CommitTarget {
                workspace,
                repository: Some(repository),
            },
            push_only,
            window,
            cx,
        );
    }

    fn open_commit_target(
        &mut self,
        target: CommitTarget,
        push_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.server.git.commit_operation.is_some()
            || self.commit_dialog.is_some()
            || self.repository_busy(target.root())
        {
            return;
        }
        let invocation = self.selected_session().and_then(|session| {
            let provider = session.provider;
            let binary = self.provider_probe(provider)?.path.clone()?;
            Some(crate::git_commit::AgentInvocation {
                provider,
                binary,
                model: self.model_for_session(session).map(str::to_owned),
                reasoning_effort: session.reasoning_effort.clone(),
            })
        });
        let checkout = self.repository_root(target.root()).to_owned();
        let cached_branch = self
            .server
            .git
            .visible_branch_snapshot
            .as_ref()
            .filter(|(path, snapshot)| path == &target.workspace && snapshot.repository == checkout)
            .map(|(_, snapshot)| snapshot);
        let snapshot = crate::git_commit::Snapshot {
            branch: cached_branch
                .and_then(|snapshot| snapshot.display_branch())
                .or_else(|| {
                    self.server
                        .git
                        .repositories
                        .checkout_branch(&target.workspace, &checkout)
                })
                .unwrap_or("HEAD")
                .to_owned(),
            additions: cached_branch.map_or(0, |snapshot| snapshot.additions),
            deletions: cached_branch.map_or(0, |snapshot| snapshot.deletions),
            ..Default::default()
        };
        let message = cx.new(|cx| {
            TextInput::new(window, cx)
                .multi_line()
                .tab_stop()
                .placeholder(if invocation.is_some() {
                    tr!("commit.message_placeholder")
                } else {
                    tr!("commit.message")
                })
        });
        let push_focus = cx.focus_handle().tab_stop(true);
        let initial_focus = if push_only {
            push_focus.clone()
        } else {
            message.read(cx).focus()
        };
        let id = Uuid::new_v4();
        let Some((source, workspace_client)) = self.server.workspace_client() else {
            self.show_warning_toast(tr!("repositories.unavailable"));
            cx.notify();
            return;
        };
        self.commit_dialog = Some(CommitDialogState {
            source: source.clone(),
            workspace_client: workspace_client.clone(),
            id,
            lifetime: Some(Arc::new(())),
            target: target.clone(),
            checkout,
            invocation,
            push_only,
            message,
            close_focus: cx.focus_handle().tab_stop(true),
            include_unstaged: target.repository.is_none(),
            snapshot,
            snapshot_loading: true,
            error: None,
            commit_focus: cx.focus_handle().tab_stop(true),
            commit_push_focus: cx.focus_handle().tab_stop(true),
            push_focus,
        });
        // Like Launcher's other deferred surfaces, the modal joins the dispatch
        // tree only after it has drawn. Focus it two frames later so typing
        // cannot fall through to the composer beneath it.
        crate::ui::menu::focus_after_mount(initial_focus, window);
        cx.notify();

        cx.spawn(async move |launcher, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { target.read_snapshot(&workspace_client) })
                .await;
            let _ = launcher.update(cx, |launcher, cx| {
                if !launcher.server.accepts(&source) {
                    if launcher.server.key() == source.key()
                        && launcher.commit_dialog.as_ref().is_some_and(|d| d.id == id)
                    {
                        launcher.invalidate_commit_dialog(cx);
                    }
                    return;
                }
                let Some(dialog) = launcher
                    .commit_dialog
                    .as_mut()
                    .filter(|dialog| dialog.id == id)
                else {
                    return;
                };
                dialog.snapshot_loading = false;
                match result {
                    Ok(snapshot) => dialog.snapshot = snapshot,
                    Err(_) => dialog.error = Some(tr!("repositories.unavailable")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Let the user copy a draft after reconnecting. The old confirmation
    /// can no longer authorize a write, including one waiting for validation.
    pub(super) fn invalidate_commit_dialog(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = self.commit_dialog.as_mut() else {
            return;
        };
        dialog.lifetime = None;
        dialog.snapshot_loading = false;
        dialog.snapshot = CommitSnapshot {
            branch: std::mem::take(&mut dialog.snapshot.branch),
            ..Default::default()
        };
        dialog.error = Some(tr!("commit.target_changed"));
        dialog
            .message
            .update(cx, |input, _| input.set_read_only(false));
        cx.notify();
    }

    pub(super) fn dismiss_commit_dialog(&mut self) -> bool {
        let Some(dialog) = self.commit_dialog.take() else {
            return false;
        };
        // Generation is read-only. Closing the dialog withdraws permission to
        // start the write, but an already-issued Git operation must finish.
        if self
            .server
            .git
            .commit_operation
            .as_ref()
            .is_some_and(|operation| {
                operation.id == dialog.id
                    && matches!(operation.pending, CommitPending::Generating(_))
            })
        {
            self.server.git.commit_operation = None;
        }
        true
    }

    fn close_commit_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.dismiss_commit_dialog() {
            return;
        }
        let focus = self.composer_focus(cx);
        window.focus(&focus, cx);
        cx.notify();
    }

    fn set_include_unstaged(&mut self, checked: bool, cx: &mut Context<Self>) {
        if self.server.git.commit_operation.is_some() {
            return;
        }
        let Some(dialog) = self.commit_dialog.as_mut() else {
            return;
        };
        if dialog.lifetime.is_none() || dialog.target.repository.is_some() || dialog.push_only {
            return;
        }
        dialog.include_unstaged = checked;
        dialog.error = None;
        cx.notify();
    }

    fn request_commit_action(
        &mut self,
        action: CommitAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.server.git.commit_operation.is_some() {
            return;
        }
        let Some(dialog) = self.commit_dialog.as_ref() else {
            return;
        };
        if dialog.lifetime.is_none()
            || !self.server.accepts(&dialog.source)
            || self.selected_workspace_path() != Some(dialog.target.workspace.as_path())
        {
            self.show_warning_toast(tr!("commit.target_changed"));
            return;
        }
        if dialog.snapshot.revision.is_none()
            || (action != CommitAction::Push
                && dialog.include_unstaged
                && !dialog
                    .source
                    .client
                    .daemon_info()
                    .capabilities
                    .iter()
                    .any(|c| c == "guardedCommit"))
        {
            self.show_warning_toast(
                "Update the daemon to verify the commit before writing.".to_owned(),
            );
            return;
        }
        if self.repository_busy(dialog.target.root()) {
            return;
        }
        let enabled = match action {
            CommitAction::Commit => dialog.can_commit(),
            CommitAction::CommitAndPush => dialog.can_commit_and_push(),
            CommitAction::Push => dialog.can_push(),
        };
        if !enabled {
            return;
        }

        let id = dialog.id;
        let target = dialog.target.clone();
        let lock_root = dialog.checkout.clone();
        let include_unstaged = dialog.include_unstaged;
        let message = dialog.message.read(cx).content().trim().to_owned();
        let window_handle = window.window_handle();
        let generate = if action != CommitAction::Push && message.is_empty() {
            let Some(invocation) = dialog.invocation.clone() else {
                if let Some(dialog) = self.commit_dialog.as_mut() {
                    dialog.error = Some(tr!("commit.agent_unavailable"));
                }
                cx.notify();
                return;
            };
            Some(invocation)
        } else {
            None
        };

        if let Some(dialog) = self.commit_dialog.as_mut() {
            dialog.error = None;
            dialog
                .message
                .update(cx, |message, _| message.set_read_only(true));
        }
        self.server.note_write();
        self.server.git.commit_operation = Some(CommitOperationState {
            id,
            target: target.clone(),
            lock_root,
            pending: if generate.is_some() {
                CommitPending::Generating(action)
            } else {
                CommitPending::Git(action)
            },
        });
        if let Some(invocation) = generate {
            self.spawn_commit_message_generation(
                id,
                action,
                target,
                include_unstaged,
                invocation,
                window_handle,
                cx,
            );
        } else {
            self.spawn_git_action(
                id,
                action,
                target,
                message,
                include_unstaged,
                window_handle,
                cx,
            );
        }
        cx.notify();
    }

    /// A disconnect may end an operation before the next catalog arrives.
    /// Retire only this dialog's reservation, without publishing a stale
    /// result or letting a generated message start a write on another host.
    fn accept_commit_result(
        &mut self,
        source: &server::Connection,
        id: Uuid,
        target: &CommitTarget,
        pending: CommitPending,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.server.key() != source.key()
            || !self
                .server
                .git
                .commit_operation
                .as_ref()
                .is_some_and(|operation| {
                    operation.id == id
                        && &operation.target == target
                        && operation.pending == pending
                })
        {
            return false;
        }
        if self.server.accepts(source) {
            return true;
        }
        self.server.git.commit_operation = None;
        self.invalidate_commit_dialog(cx);
        false
    }

    fn spawn_commit_message_generation(
        &mut self,
        id: Uuid,
        action: CommitAction,
        target: CommitTarget,
        include_unstaged: bool,
        invocation: crate::git_commit::AgentInvocation,
        window_handle: gpui::AnyWindowHandle,
        cx: &mut Context<Self>,
    ) {
        let Some(dialog) = self.commit_dialog.as_ref().filter(|d| d.id == id) else {
            self.server.git.commit_operation = None;
            return;
        };
        let source = dialog.source.clone();
        let workspace_client = dialog.workspace_client.clone();
        cx.spawn(async move |launcher, cx| {
            let operation = target.generate(include_unstaged, invocation);
            let result = cx
                .background_executor()
                .spawn(async move {
                    match workspace_client.request(operation) {
                        Ok(WorkspaceResult::CommitMessage { message })
                            if !message.trim().is_empty() =>
                        {
                            Ok(message.trim().to_owned())
                        }
                        _ => Err(tr!("commit.agent_unavailable")),
                    }
                })
                .await;
            let _ = launcher.update(cx, |launcher, cx| {
                if !launcher.accept_commit_result(
                    &source,
                    id,
                    &target,
                    CommitPending::Generating(action),
                    cx,
                ) {
                    return;
                }
                match result {
                    Ok(message) => {
                        if let Some(operation) = launcher.server.git.commit_operation.as_mut() {
                            operation.pending = CommitPending::Git(action);
                        }
                        if let Some(dialog) = launcher
                            .commit_dialog
                            .as_mut()
                            .filter(|dialog| dialog.id == id)
                        {
                            dialog
                                .message
                                .update(cx, |input, cx| input.set_content(message.clone(), cx));
                        }
                        launcher.spawn_git_action(
                            id,
                            action,
                            target,
                            message,
                            include_unstaged,
                            window_handle,
                            cx,
                        );
                    }
                    Err(error) => {
                        launcher.server.git.commit_operation = None;
                        if let Some(dialog) = launcher
                            .commit_dialog
                            .as_mut()
                            .filter(|dialog| dialog.id == id)
                        {
                            dialog.error = Some(error);
                            dialog
                                .message
                                .update(cx, |message, _| message.set_read_only(false));
                        } else {
                            launcher.show_toast(error);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn spawn_git_action(
        &mut self,
        id: Uuid,
        action: CommitAction,
        target: CommitTarget,
        message: String,
        include_unstaged: bool,
        window_handle: gpui::AnyWindowHandle,
        cx: &mut Context<Self>,
    ) {
        let Some(dialog) = self.commit_dialog.as_ref().filter(|dialog| dialog.id == id) else {
            self.server.git.commit_operation = None;
            return;
        };
        let confirmed = dialog.snapshot.clone();
        let Some(lifetime) = dialog.lifetime.as_ref().map(Arc::downgrade) else {
            self.server.git.commit_operation = None;
            return;
        };
        let source = dialog.source.clone();
        let workspace_client = dialog.workspace_client.clone();
        if !self.server.accepts(&source)
            || self.selected_workspace_path() != Some(target.workspace.as_path())
        {
            self.server.git.commit_operation = None;
            self.invalidate_commit_dialog(cx);
            return;
        }
        cx.spawn(async move |launcher, cx| {
            let checkout = target.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    if confirmed.revision.is_none()
                        || (action != CommitAction::Push && include_unstaged)
                    {
                        let current = checkout.read_snapshot(&workspace_client).ok();
                        if lifetime.upgrade().is_none() {
                            return None;
                        }
                        let error = match current.as_ref() {
                            Some(snapshot) => {
                                confirmation_error(&confirmed, snapshot, action, include_unstaged)
                            }
                            None => Some("selected repository unavailable"),
                        };
                        if let Some(detail) = error {
                            return Some(Err(commit_failure(action, detail, &confirmed, current)));
                        }
                    }
                    let operation = checkout.operation(
                        action,
                        message,
                        include_unstaged,
                        confirmed.revision.clone(),
                    );
                    let result = match workspace_client.request(operation) {
                        Ok(WorkspaceResult::Ack) => Ok(()),
                        Ok(WorkspaceResult::CommitPushFailed { target_changed }) => {
                            let reason = if target_changed {
                                "commit succeeded but push failed: Git target changed since inspection"
                            } else {
                                "commit succeeded but push failed"
                            };
                            return Some(Err(commit_failure(CommitAction::CommitAndPush, reason,
                                &confirmed, checkout.read_snapshot(&workspace_client).ok())));
                        }
                        Ok(_) => Err(anyhow::anyhow!(
                            "the daemon returned an invalid Git response"
                        )),
                        Err(error) => Err(error),
                    };
                    Some(result.map_err(|error| {
                        commit_failure(
                            action,
                            &error.to_string(),
                            &confirmed,
                            checkout.read_snapshot(&workspace_client).ok(),
                        )
                    }))
                })
                .await;
            let focus = launcher.update(cx, |launcher, cx| {
                if !launcher.accept_commit_result(&source, id, &target, CommitPending::Git(action), cx) {
                    return None;
                }
                launcher.server.git.commit_operation = None;
                let Some(result) = result else {
                    cx.notify();
                    return None;
                };
                launcher.refresh_changed_repository(&target.workspace, target.root(), cx);
                let focus = match result {
                    Ok(()) => {
                        let dialog_was_open = launcher
                            .commit_dialog
                            .as_ref()
                            .is_some_and(|dialog| dialog.id == id);
                        if dialog_was_open {
                            launcher.commit_dialog = None;
                        }
                        let message = match action {
                            CommitAction::Commit => tr!("commit.committed"),
                            CommitAction::CommitAndPush => tr!("commit.committed_and_pushed"),
                            CommitAction::Push => tr!("commit.pushed"),
                        };
                        launcher.show_success_toast(match target.label() {
                            Some(label) => format!("{label} · {message}"),
                            None => message,
                        });
                        dialog_was_open.then(|| launcher.composer_focus(cx))
                    }
                    Err(CommitFailure {
                        message: error,
                        committed,
                        snapshot,
                    }) => {
                        if let Some(dialog) = launcher
                            .commit_dialog
                            .as_mut()
                            .filter(|dialog| dialog.id == id)
                        {
                            dialog.error = Some(error);
                            dialog.snapshot = snapshot;
                            dialog.snapshot_loading = false;
                            if committed {
                                // A retry can only push, even if another file
                                // has been staged since the successful commit.
                                dialog.push_only = true;
                                Some(dialog.push_focus.clone())
                            } else {
                                dialog
                                    .message
                                    .update(cx, |message, _| message.set_read_only(false));
                                None
                            }
                        } else {
                            launcher.show_toast(match target.label() {
                                Some(label) => format!("{label} · {error}"),
                                None => error,
                            });
                            None
                        }
                    }
                };
                cx.notify();
                focus
            });
            if let Ok(Some(focus)) = focus {
                let _ = window_handle.update(cx, |_, window, cx| window.focus(&focus, cx));
            }
        })
        .detach();
    }

    pub(super) fn render_commit_dialog(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let dialog = self.commit_dialog.as_ref()?;
        if dialog.source.key() != self.server.key() {
            return None;
        }
        let theme = Theme::current(cx);
        let branch = dialog.snapshot.branch.clone();
        let push_only = dialog.push_only;
        let review = dialog.target.repository.is_some();
        let repository = dialog.target.checkout_label(&dialog.checkout);
        let busy = self.repository_busy(dialog.target.root());
        let message = dialog.message.clone();
        let include_unstaged = dialog.include_unstaged;
        let pending = self
            .server
            .git
            .commit_operation
            .as_ref()
            .filter(|operation| operation.id == dialog.id)
            .map(|operation| operation.pending);
        let include_enabled = pending.is_none() && dialog.lifetime.is_some();
        let (additions, deletions) = dialog.displayed_counts();
        let ready = !busy && pending.is_none() && dialog.lifetime.is_some();
        let destination = dialog.snapshot.push_destination.as_deref();
        let can_commit = ready && dialog.can_commit();
        let can_push = ready && dialog.can_push();
        let pending_status = pending.map(commit_pending_status_label);
        let error = dialog.error.clone();
        let show_counts = !push_only && !dialog.snapshot_loading && dialog.snapshot.has_staged;
        let review_hint = if !review || error.is_some() {
            None
        } else if dialog.snapshot_loading {
            Some(tr!("common.loading"))
        } else if push_only {
            Some(if dialog.can_push() {
                tr!("commit.confirm_push")
            } else {
                tr!("commit.push_unavailable")
            })
        } else {
            Some(if dialog.snapshot.has_staged {
                tr!("commit.staged_only")
            } else {
                tr!("commit.stage_first")
            })
        };
        let weak = cx.entity().downgrade();

        let include = (!review && !push_only).then(|| {
            include_unstaged_checkbox(
                include_unstaged,
                include_enabled,
                additions,
                deletions,
                &theme,
            )
            .on_change(
                cx.listener(|this, checked: &bool, _, cx| this.set_include_unstaged(*checked, cx)),
            )
        });

        let commit_active = pending.is_some_and(|pending| match pending {
            CommitPending::Generating(action) | CommitPending::Git(action) => {
                action == CommitAction::Commit
            }
        });
        let commit = render_commit_action_row(
            "commit-dialog-commit",
            &dialog.commit_focus,
            "icons/git-commit-horizontal.svg",
            if commit_active {
                pending_status
                    .clone()
                    .unwrap_or_else(|| tr!("commit.commit"))
            } else {
                tr!("commit.commit")
            },
            can_commit,
            commit_active,
            None,
            Some(crate::platform::primary_shortcut("⌘↩", "Ctrl+Enter")),
            CommitAction::Commit,
            weak.clone(),
            &theme,
        );
        let commit_and_push_active = pending.is_some_and(|pending| match pending {
            CommitPending::Generating(action) | CommitPending::Git(action) => {
                action == CommitAction::CommitAndPush
            }
        });
        let commit_and_push = render_commit_action_row(
            "commit-dialog-commit-and-push",
            &dialog.commit_push_focus,
            "icons/cloud-upload.svg",
            if commit_and_push_active {
                pending_status
                    .clone()
                    .unwrap_or_else(|| tr!("commit.commit_and_push"))
            } else {
                tr!("commit.commit_and_push")
            },
            ready && dialog.can_commit_and_push(),
            commit_and_push_active,
            destination,
            None,
            CommitAction::CommitAndPush,
            weak.clone(),
            &theme,
        );
        let push_active = pending == Some(CommitPending::Git(CommitAction::Push));
        let push = render_commit_action_row(
            "commit-dialog-push",
            &dialog.push_focus,
            "icons/cloud-upload.svg",
            if push_active {
                pending_status.unwrap_or_else(|| tr!("commit.push"))
            } else {
                tr!("commit.push")
            },
            can_push,
            push_active,
            destination,
            push_only.then(|| crate::platform::primary_shortcut("⌘↩", "Ctrl+Enter")),
            CommitAction::Push,
            weak,
            &theme,
        );

        let card = div()
            .id("commit-dialog-card")
            .role(gpui::Role::Dialog)
            .aria_label(if push_only {
                tr!("commit.push")
            } else {
                tr!("commit.commit")
            })
            .key_context(DIALOG_CONTEXT)
            .on_action(
                cx.listener(move |launcher, _: &ConfirmCommitDialog, window, cx| {
                    let action = if push_only {
                        CommitAction::Push
                    } else {
                        CommitAction::Commit
                    };
                    launcher.request_commit_action(action, window, cx)
                }),
            )
            .on_action(
                cx.listener(|launcher, _: &DismissCommitDialog, window, cx| {
                    launcher.close_commit_dialog(window, cx)
                }),
            )
            .tab_group()
            .tab_stop(false)
            .w_full()
            .max_w(px(420.0))
            .overflow_hidden()
            .rounded(tokens::radius::lg())
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.raised)
            .flex()
            .flex_col()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .h(px(44.0))
                    .px(tokens::space::lg())
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(tokens::space::sm())
                    .text_size(tokens::font::headline())
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .child(icon(
                        "icons/folder.svg",
                        tokens::size::ICON_MD,
                        theme.text_secondary,
                    ))
                    .child(
                        div()
                            .id("commit-repository")
                            .min_w_0()
                            .max_w(gpui::relative(0.55))
                            .truncate()
                            .tooltip(Tooltip::text(dialog.checkout.display().to_string()))
                            .child(repository),
                    )
                    .child(icon(
                        "icons/git-branch.svg",
                        tokens::size::ICON_MD,
                        theme.text_secondary,
                    ))
                    .child(
                        div()
                            .id("commit-branch")
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .tooltip(Tooltip::text(branch.clone()))
                            .child(branch),
                    )
                    .child(
                        icon_button("commit-close", "icons/x.svg", theme)
                            .track_focus(&dialog.close_focus)
                            .tab_index(0)
                            .tab_stop(true)
                            .flex_none()
                            .tooltip(tr!("common.close"))
                            .on_activation(cx, |this, window, cx| {
                                this.close_commit_dialog(window, cx)
                            }),
                    ),
            )
            .when(!push_only, |card| {
                card.child(
                    div()
                        .h(px(112.0))
                        .px(px(16.0))
                        .py(px(10.0))
                        .text_size(tokens::font::headline())
                        .line_height(sp(21.0))
                        .text_color(theme.text)
                        .child(message),
                )
            })
            .when_some(include, |card, include| {
                card.child(div().px(px(8.0)).child(include))
            })
            .when_some(review_hint, |card, hint| {
                card.child(
                    div()
                        .px(tokens::space::lg())
                        .pb(tokens::space::md())
                        .flex()
                        .items_center()
                        .gap(tokens::space::sm())
                        .text_size(tokens::font::body())
                        .text_color(theme.text_secondary)
                        .child(div().min_w_0().flex_1().child(hint))
                        .when(show_counts, |row| {
                            row.child(
                                div()
                                    .text_color(theme.success)
                                    .child(format!("+{}", grouped_number(additions))),
                            )
                            .child(
                                div()
                                    .text_color(theme.danger)
                                    .child(format!("-{}", grouped_number(deletions))),
                            )
                        }),
                )
            })
            .when_some(error, |card, error| {
                use gpui_component::Sizable as _;
                card.child(div().px(px(12.0)).pb(px(10.0)).child(
                    gpui_component::alert::Alert::error("commit-dialog-error", error).small(),
                ))
            })
            .child(h_divider(theme.border).mx(px(8.0)))
            .child(
                div()
                    .p(px(8.0))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .when(!push_only, |row| row.child(commit).child(commit_and_push))
                    .when(!review || push_only, |row| row.child(push)),
            );

        let scrim = tokens::scrim::modal(&theme);
        let layer = div()
            .id("commit-dialog-layer")
            .absolute()
            .inset_0()
            .occlude()
            .bg(scrim)
            .p(tokens::space::xxl())
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|launcher, _, window, cx| launcher.close_commit_dialog(window, cx)),
            )
            .child(card);
        Some(gpui::deferred(layer).with_priority(4).into_any_element())
    }
}

fn include_unstaged_checkbox(
    include_unstaged: bool,
    include_enabled: bool,
    additions: u64,
    deletions: u64,
    theme: &Theme,
) -> gpui_component::checkbox::Checkbox {
    use gpui_component::Disableable as _;
    gpui_component::checkbox::Checkbox::new("commit-dialog-include-unstaged")
        .checked(include_unstaged)
        .disabled(!include_enabled)
        .accessibility_label(tr!("commit.include_unstaged"))
        .h(px(44.0))
        .w_full()
        .px(tokens::space::md())
        .items_center()
        .rounded(tokens::radius::md())
        .child(
            div()
                .flex()
                .w_full()
                .items_center()
                .gap(px(10.0))
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .text_size(tokens::font::body())
                        .text_color(if include_enabled {
                            theme.text
                        } else {
                            theme.text_ghost
                        })
                        .child(tr!("commit.include_unstaged")),
                )
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .text_size(tokens::font::body())
                        .font_weight(FontWeight::MEDIUM)
                        .child(
                            div()
                                .text_color(theme.success)
                                .child(format!("+{}", grouped_number(additions))),
                        )
                        .child(
                            div()
                                .text_color(theme.danger)
                                .child(format!("-{}", grouped_number(deletions))),
                        ),
                ),
        )
}

#[allow(clippy::too_many_arguments)]
fn render_commit_action_row(
    id: &'static str,
    focus: &FocusHandle,
    icon_path: &'static str,
    label: String,
    enabled: bool,
    active: bool,
    destination: Option<&str>,
    shortcut: Option<&'static str>,
    action: CommitAction,
    weak: WeakEntity<Launcher>,
    theme: &Theme,
) -> gpui_component::button::Button {
    let foreground = if enabled {
        theme.text
    } else if active {
        theme.text_secondary
    } else {
        theme.text_ghost
    };
    let indicator = if active {
        crate::ui::spinner(15.0, foreground)
    } else {
        icon(icon_path, 15.0, foreground).into_any_element()
    };
    crate::ui::button::dialog_action(
        id,
        focus,
        label,
        enabled,
        foreground,
        indicator,
        destination,
        shortcut,
        theme,
    )
    .on_click(move |_, window, cx| {
        let _ = weak.update(cx, |launcher, cx| {
            launcher.request_commit_action(action, window, cx)
        });
        cx.stop_propagation();
    })
}

fn grouped_number(value: u64) -> String {
    let digits = value.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, character) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(character);
    }
    grouped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn unstaged_counts_and_label_share_one_checkbox(cx: &mut gpui::TestAppContext) {
        struct Harness {
            enabled: bool,
            changes: Vec<bool>,
        }
        impl gpui::Render for Harness {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                div().w(px(430.)).child(
                    include_unstaged_checkbox(
                        self.changes.last().copied().unwrap_or(false),
                        self.enabled,
                        123,
                        456,
                        &Theme::current(cx),
                    )
                    .debug_selector(|| "include-row".into())
                    .on_change(cx.listener(|this, value: &bool, _, cx| {
                        this.changes.push(*value);
                        cx.notify();
                    })),
                )
            }
        }
        cx.update(gpui_component::init);
        let (harness, cx) = cx.add_window_view(|_, _| Harness {
            enabled: true,
            changes: Vec::new(),
        });
        cx.run_until_parked();
        let row = cx.debug_bounds("include-row").unwrap();
        let counts = gpui::point(row.right() - px(30.), row.center().y);
        cx.simulate_click(counts, gpui::Modifiers::none());
        cx.simulate_click(row.center(), gpui::Modifiers::none());
        cx.update(|window, cx| window.focus_next(cx));
        for key in ["space", "enter", "shift-enter"] {
            cx.simulate_keystrokes(key);
            cx.simulate_event(gpui::KeyUpEvent {
                keystroke: gpui::Keystroke::parse(key).unwrap(),
            });
        }
        cx.update(|_, cx| {
            harness.update(cx, |harness, cx| {
                assert_eq!(harness.changes, [true, false, true, false]);
                harness.enabled = false;
                cx.notify();
            })
        });
        cx.run_until_parked();
        cx.simulate_click(counts, gpui::Modifiers::none());
        cx.read_entity(&harness, |state, _| assert_eq!(state.changes.len(), 4));
    }

    #[test]
    fn a_pending_commit_only_reserves_its_own_servers_checkout() {
        let root = PathBuf::from("workspace");
        let child = root.join("child");
        let mut a = git_scope::GitScope::default();
        let b = git_scope::GitScope::default();
        a.commit_operation = Some(CommitOperationState {
            id: Uuid::new_v4(),
            target: CommitTarget {
                workspace: root.clone(),
                repository: Some(child.clone()),
            },
            lock_root: child.clone(),
            pending: CommitPending::Generating(CommitAction::Commit),
        });
        assert!(a.busy() && a.repository_busy(&child));
        assert!(!a.repository_busy(&root));
        assert!(!b.busy() && !b.repository_busy(&child));
        a.commit_operation.as_mut().unwrap().pending = CommitPending::Git(CommitAction::Commit);
        assert!(a.busy() && a.repository_busy(&child));
        a.commit_operation = None;
        assert!(!a.busy() && !a.repository_busy(&child));
    }

    #[test]
    fn review_operations_pin_the_child_checkout_for_inspection_commit_and_push() {
        let workspace = PathBuf::from("/project");
        let repository = workspace.join("apps/api");
        let target = CommitTarget {
            workspace: workspace.clone(),
            repository: Some(repository.clone()),
        };
        assert_eq!(target.label().as_deref(), Some("apps/api"));
        assert!(matches!(
            target.inspect(),
            WorkspaceOperation::InspectCommit { cwd, repository: Some(root) }
                if cwd == workspace && root == repository
        ));
        let invocation = crate::git_commit::AgentInvocation {
            provider: ProviderKind::Codex,
            binary: "codex".into(),
            model: None,
            reasoning_effort: None,
        };
        assert!(matches!(
            target.generate(true, invocation),
            WorkspaceOperation::GenerateCommitMessage { cwd, repository: Some(root), include_unstaged: false, .. }
                if cwd == workspace && root == repository
        ));
        for action in [CommitAction::Commit, CommitAction::CommitAndPush] {
            assert!(matches!(
                target.operation(action, "message".into(), true, Some("seen".into())),
                WorkspaceOperation::ReviewCommit { cwd, repository: root, push, expected_revision: Some(revision), .. }
                    if cwd == workspace && root == repository && push == (action == CommitAction::CommitAndPush) && revision == "seen"
            ));
        }
        assert!(matches!(
            target.operation(CommitAction::Push, String::new(), false, Some("new".into())),
            WorkspaceOperation::ReviewPush { cwd, repository: root, expected_revision: Some(revision) }
                if cwd == workspace && root == repository && revision == "new"
        ));
    }

    #[test]
    fn task_commit_keeps_its_existing_include_unstaged_option() {
        let workspace = PathBuf::from("/project");
        let target = CommitTarget {
            workspace: workspace.clone(),
            repository: None,
        };
        assert_eq!(target.checkout_label(&workspace), "project");
        assert_eq!(
            CommitTarget {
                workspace: workspace.join("src"),
                repository: None,
            }
            .checkout_label(&workspace),
            "project"
        );
        assert!(matches!(
            target.operation(CommitAction::Commit, "message".into(), true, Some("seen".into())),
            WorkspaceOperation::Commit { cwd, include_unstaged: true, push: false, expected_revision: Some(revision), .. }
                if cwd == workspace && revision == "seen"
        ));
        assert!(matches!(
            target.operation(CommitAction::Push, String::new(), false, Some("new".into())),
            WorkspaceOperation::Push { cwd, expected_revision: Some(revision) }
                if cwd == workspace && revision == "new"
        ));
    }

    #[test]
    fn retry_only_reuses_a_fresh_snapshot_for_the_same_branch_and_destination() {
        let initial = CommitSnapshot {
            branch: "topic".into(),
            push_destination: Some("origin/topic".into()),
            has_staged: true,
            revision: Some("before".into()),
            ..Default::default()
        };
        let current = CommitSnapshot {
            can_push: true,
            revision: Some("after".into()),
            ..initial.clone()
        };
        let failed = |snapshot| {
            commit_failure(
                CommitAction::CommitAndPush,
                "commit succeeded but push failed",
                &initial,
                snapshot,
            )
        };
        let retry = failed(Some(current.clone()));
        assert!(retry.committed);
        assert!(retry.snapshot.can_push);
        assert_eq!(retry.snapshot.revision.as_deref(), Some("after"));
        for snapshot in [
            None,
            Some(CommitSnapshot {
                branch: "main".into(),
                ..current.clone()
            }),
            Some(CommitSnapshot {
                push_destination: Some("fork/topic".into()),
                ..current.clone()
            }),
        ] {
            let failed = failed(snapshot);
            assert!(failed.committed);
            assert!(!failed.snapshot.can_push);
            assert!(!failed.snapshot.has_staged);
        }
        let stale = commit_failure(
            CommitAction::Push,
            "Git target changed since inspection",
            &initial,
            Some(current),
        );
        assert!(!stale.snapshot.can_push);
    }

    #[test]
    fn legacy_daemons_recheck_the_confirmed_scope_before_writing() {
        let initial = CommitSnapshot {
            branch: "topic".into(),
            has_staged: true,
            ..Default::default()
        };
        let current = CommitSnapshot {
            additions: 42,
            ..initial.clone()
        };
        assert!(confirmation_error(&initial, &current, CommitAction::Commit, false).is_none());
        assert!(confirmation_error(&initial, &current, CommitAction::Commit, true).is_some());
        let moved = CommitSnapshot {
            branch: "main".into(),
            can_push: true,
            ..initial.clone()
        };
        assert!(confirmation_error(&initial, &moved, CommitAction::Push, false).is_some());
    }

    #[test]
    fn new_daemons_require_an_explicit_push_target_for_ordinary_and_review_commits() {
        let mut snapshot = CommitSnapshot::default();
        assert!(has_push_target(&snapshot, false));
        assert!(!has_push_target(&snapshot, true));
        snapshot.revision = Some("checked".into());
        assert!(!has_push_target(&snapshot, false));
        snapshot.push_destination = Some("origin/main".into());
        assert!(has_push_target(&snapshot, true));
        assert!(has_push_target(&snapshot, false));
    }

    #[test]
    fn groups_change_counts() {
        assert_eq!(grouped_number(0), "0");
        assert_eq!(grouped_number(2_849), "2,849");
        assert_eq!(grouped_number(1_234_567), "1,234,567");
    }
}
