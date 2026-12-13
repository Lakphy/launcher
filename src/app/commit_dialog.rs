//! Modal Git commit/push flow opened from the Environment summary or review.
//!
//! Git inspection, mutation, and one-shot agent CLI generation all run on the
//! background executor. UI surfaces only paint the cached state below.

use gpui::{KeyBinding, actions};
use launcher_client::WorkspaceOperation;

use super::*;

actions!(
    launcher_commit_dialog,
    [ConfirmCommitDialog, DismissCommitDialog]
);

const DIALOG_CONTEXT: &str = "CommitDialog";
const DIALOG_INPUT_CONTEXT: &str = "CommitDialog > TextInput";

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new(
            "secondary-enter",
            ConfirmCommitDialog,
            Some(DIALOG_INPUT_CONTEXT),
        ),
        KeyBinding::new("secondary-enter", ConfirmCommitDialog, Some(DIALOG_CONTEXT)),
        KeyBinding::new("escape", DismissCommitDialog, Some(DIALOG_CONTEXT)),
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
        let root = self.repository.as_ref()?;
        let label = root
            .strip_prefix(&self.workspace)
            .ok()
            .filter(|path| !path.as_os_str().is_empty())
            .map(Path::as_os_str)
            .or_else(|| root.file_name())
            .unwrap_or(root.as_os_str());
        Some(label.to_string_lossy().into_owned())
    }

    fn inspect(&self) -> WorkspaceOperation {
        WorkspaceOperation::InspectCommit {
            cwd: self.root().to_owned(),
            repository: self.repository.clone(),
        }
    }

    fn operation(
        &self,
        action: CommitAction,
        message: String,
        include_unstaged: bool,
    ) -> WorkspaceOperation {
        let cwd = self.workspace.clone();
        let push = action == CommitAction::CommitAndPush;
        match (&self.repository, action) {
            (Some(repository), CommitAction::Push) => WorkspaceOperation::ReviewPush {
                cwd,
                repository: repository.clone(),
            },
            (Some(repository), _) => WorkspaceOperation::ReviewCommit {
                cwd,
                repository: repository.clone(),
                message,
                push,
            },
            (None, CommitAction::Push) => WorkspaceOperation::Push { cwd },
            (None, _) => WorkspaceOperation::Commit {
                cwd,
                message,
                include_unstaged,
                push,
            },
        }
    }
}

pub(super) struct CommitOperationState {
    id: Uuid,
    target: CommitTarget,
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
    id: Uuid,
    target: CommitTarget,
    invocation: Option<crate::git_commit::AgentInvocation>,
    push_only: bool,
    message: Entity<TextInput>,
    close_focus: FocusHandle,
    include_unstaged: bool,
    snapshot: crate::git_commit::Snapshot,
    snapshot_loading: bool,
    error: Option<String>,
    include_focus: FocusHandle,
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
        self.can_commit()
            && (self.target.repository.is_none() || self.snapshot.push_destination.is_some())
    }

    fn can_push(&self) -> bool {
        (self.target.repository.is_none()
            || (self.push_only && self.snapshot.push_destination.is_some()))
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
        self.commit_operation
            .as_ref()
            .map(CommitOperationState::status_label)
    }

    pub(super) fn pending_commit_repository(&self) -> Option<&Path> {
        self.commit_operation
            .as_ref()
            .map(|operation| operation.target.root())
    }

    pub(super) fn open_commit_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.selected_workspace_path().map(Path::to_owned) else {
            self.show_warning_toast(tr!("commit.no_task"));
            cx.notify();
            return;
        };
        self.open_commit_target(
            CommitTarget {
                workspace,
                repository: None,
            },
            false,
            window,
            cx,
        );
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
        if self.commit_operation.is_some()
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
        let cached_branch = self
            .visible_branch_snapshot
            .as_ref()
            .filter(|(path, _)| path == target.root())
            .map(|(_, snapshot)| snapshot);
        let snapshot = crate::git_commit::Snapshot {
            branch: cached_branch
                .and_then(|snapshot| snapshot.display_branch())
                .unwrap_or("HEAD")
                .to_owned(),
            additions: cached_branch.map_or(0, |snapshot| snapshot.additions),
            deletions: cached_branch.map_or(0, |snapshot| snapshot.deletions),
            ..Default::default()
        };
        let message = cx.new(|cx| {
            TextInput::new(window, cx)
                .multi_line()
                .placeholder(if invocation.is_some() {
                    tr!("commit.message_placeholder")
                } else {
                    tr!("commit.message")
                })
        });
        let push_focus = cx.focus_handle();
        let initial_focus = if push_only {
            push_focus.clone()
        } else {
            message.read(cx).focus()
        };
        let id = Uuid::new_v4();
        self.commit_dialog = Some(CommitDialogState {
            id,
            target: target.clone(),
            invocation,
            push_only,
            message,
            close_focus: cx.focus_handle(),
            include_unstaged: target.repository.is_none(),
            snapshot,
            snapshot_loading: true,
            error: None,
            include_focus: cx.focus_handle(),
            commit_focus: cx.focus_handle(),
            commit_push_focus: cx.focus_handle(),
            push_focus,
        });
        // Like Launcher's other deferred surfaces, the modal joins the dispatch
        // tree only after it has drawn. Focus it two frames later so typing
        // cannot fall through to the composer beneath it.
        window.on_next_frame(move |window, _| {
            window.on_next_frame(move |window, cx| window.focus(&initial_focus, cx));
        });
        cx.notify();

        let workspace_client = launcher_client::WorkspaceClient::new(self.daemon.client());
        cx.spawn(async move |launcher, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    match workspace_client.request(target.inspect()) {
                        Ok(launcher_client::WorkspaceResult::CommitSnapshot { snapshot }) => {
                            Ok(snapshot)
                        }
                        Ok(_) => Err("the daemon returned an invalid Git response".to_owned()),
                        Err(error) => Err(error.to_string()),
                    }
                })
                .await;
            let _ = launcher.update(cx, |launcher, cx| {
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
                    Err(error) => {
                        dialog.error = Some(if dialog.target.repository.is_some() {
                            tr!("repositories.unavailable")
                        } else {
                            error
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn close_commit_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.commit_dialog.take().is_none() {
            return;
        }
        let focus = self.composer_focus(cx);
        window.focus(&focus, cx);
        cx.notify();
    }

    fn toggle_include_unstaged(&mut self, cx: &mut Context<Self>) {
        if self.commit_operation.is_some() {
            return;
        }
        let Some(dialog) = self.commit_dialog.as_mut() else {
            return;
        };
        if dialog.target.repository.is_some() {
            return;
        }
        dialog.include_unstaged = !dialog.include_unstaged;
        dialog.error = None;
        cx.notify();
    }

    fn request_commit_action(
        &mut self,
        action: CommitAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.commit_operation.is_some() {
            return;
        }
        let Some(dialog) = self.commit_dialog.as_ref() else {
            return;
        };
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
        let include_unstaged = dialog.include_unstaged;
        let invocation = dialog.invocation.clone();
        let message = dialog.message.read(cx).content().trim().to_owned();
        let window_handle = window.window_handle();

        if action != CommitAction::Push && message.is_empty() {
            let Some(invocation) = invocation else {
                if let Some(dialog) = self.commit_dialog.as_mut() {
                    dialog.error = Some(tr!("commit.agent_unavailable"));
                }
                cx.notify();
                return;
            };
            if let Some(dialog) = self.commit_dialog.as_mut() {
                dialog.error = None;
                dialog
                    .message
                    .update(cx, |message, _| message.set_read_only(true));
            }
            self.commit_operation = Some(CommitOperationState {
                id,
                target: target.clone(),
                pending: CommitPending::Generating(action),
            });
            self.spawn_commit_message_generation(
                id,
                action,
                target,
                include_unstaged,
                invocation,
                window_handle,
                cx,
            );
            cx.notify();
            return;
        }

        if let Some(dialog) = self.commit_dialog.as_mut() {
            dialog.error = None;
            dialog
                .message
                .update(cx, |message, _| message.set_read_only(true));
        }
        self.commit_operation = Some(CommitOperationState {
            id,
            target: target.clone(),
            pending: CommitPending::Git(action),
        });
        self.spawn_git_action(
            id,
            action,
            target,
            message,
            include_unstaged,
            window_handle,
            cx,
        );
        cx.notify();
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
        let workspace_client = launcher_client::WorkspaceClient::new(self.daemon.client());
        cx.spawn(async move |launcher, cx| {
            let generation_target = target.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    match workspace_client.request(WorkspaceOperation::GenerateCommitMessage {
                        cwd: generation_target.root().to_owned(),
                        repository: generation_target.repository,
                        include_unstaged,
                        invocation,
                    }) {
                        Ok(launcher_client::WorkspaceResult::CommitMessage { message }) => {
                            Ok(message)
                        }
                        Ok(_) => {
                            Err("the daemon returned an invalid commit message response".into())
                        }
                        Err(error) => Err(error.to_string()),
                    }
                })
                .await;
            let _ = launcher.update(cx, |launcher, cx| {
                let current = launcher.commit_operation.as_ref().is_some_and(|operation| {
                    operation.id == id
                        && operation.target == target
                        && operation.pending == CommitPending::Generating(action)
                });
                if !current {
                    return;
                }
                match result {
                    Ok(message) => {
                        if let Some(operation) = launcher.commit_operation.as_mut() {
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
                        launcher.commit_operation = None;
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
        let workspace_client = launcher_client::WorkspaceClient::new(self.daemon.client());
        cx.spawn(async move |launcher, cx| {
            let operation = target.operation(action, message, include_unstaged);
            let inspect = target.inspect();
            let result = cx
                .background_executor()
                .spawn(async move {
                    let result = match workspace_client.request(operation) {
                        Ok(launcher_client::WorkspaceResult::Ack) => Ok(()),
                        Ok(_) => Err(anyhow::anyhow!(
                            "the daemon returned an invalid Git response"
                        )),
                        Err(error) => Err(error),
                    };
                    let snapshot = result.as_ref().err().and_then(|_| {
                        match workspace_client.request(inspect) {
                            Ok(launcher_client::WorkspaceResult::CommitSnapshot { snapshot }) => {
                                Some(snapshot)
                            }
                            _ => None,
                        }
                    });
                    (result.map_err(|error| error.to_string()), snapshot)
                })
                .await;
            let focus = launcher.update(cx, |launcher, cx| {
                let current = launcher.commit_operation.as_ref().is_some_and(|operation| {
                    operation.id == id
                        && operation.target == target
                        && operation.pending == CommitPending::Git(action)
                });
                if !current {
                    return None;
                }
                let (result, refreshed_snapshot) = result;
                launcher.commit_operation = None;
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
                    Err(error) => {
                        let committed = action == CommitAction::CommitAndPush
                            && target.repository.is_some()
                            && error.contains("commit succeeded but push failed");
                        let error = if target.repository.is_none() {
                            error
                        } else if committed {
                            tr!("commit.push_failed_after_commit")
                        } else if error.contains("there are no staged changes") {
                            tr!("commit.stage_first")
                        } else if action == CommitAction::Push {
                            tr!("commit.push_failed")
                        } else {
                            tr!("commit.commit_failed")
                        };
                        if let Some(dialog) = launcher
                            .commit_dialog
                            .as_mut()
                            .filter(|dialog| dialog.id == id)
                        {
                            dialog.error = Some(error);
                            if let Some(snapshot) = refreshed_snapshot {
                                dialog.snapshot = snapshot;
                                dialog.snapshot_loading = false;
                            }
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
        let theme = Theme::current(cx);
        let branch = dialog.snapshot.branch.clone();
        let push_only = dialog.push_only;
        let review = dialog.target.repository.is_some();
        let repository = dialog.target.label();
        let busy = self.repository_busy(dialog.target.root());
        let message = dialog.message.clone();
        let include_unstaged = dialog.include_unstaged;
        let pending = self
            .commit_operation
            .as_ref()
            .filter(|operation| operation.id == dialog.id)
            .map(|operation| operation.pending);
        let include_enabled = pending.is_none();
        let (additions, deletions) = dialog.displayed_counts();
        let ready = !busy && pending.is_none();
        let destination = dialog
            .snapshot
            .push_destination
            .as_deref()
            .filter(|_| review);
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

        let include = (!review).then(|| {
            let click_weak = weak.clone();
            let key_weak = weak.clone();
            div()
                .id("commit-dialog-include-unstaged")
                .track_focus(&dialog.include_focus)
                .when(include_enabled, |row| row.tab_index(0))
                .h(px(44.0))
                .w_full()
                .px(tokens::space::md())
                .rounded(tokens::radius::md())
                .border_1()
                .border_color(gpui::transparent_black())
                .flex()
                .items_center()
                .gap(px(10.0))
                .when(!include_enabled, |row| row.cursor_default())
                .focus_visible(|style| style.border_color(theme.accent))
                .when(include_enabled, |row| {
                    row.cursor_pointer().hover(|style| style.bg(theme.overlay))
                })
                .child(
                    div()
                        .size(px(16.0))
                        .rounded(tokens::radius::xs())
                        .border_1()
                        .border_color(if include_unstaged {
                            theme.accent
                        } else {
                            theme.border_strong
                        })
                        .bg(if include_unstaged {
                            theme.accent
                        } else {
                            theme.inset
                        })
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(include_unstaged, |checkbox| {
                            checkbox.child(icon(
                                "icons/check.svg",
                                tokens::size::ICON_XS,
                                theme.on_inverse,
                            ))
                        }),
                )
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
                )
                .when(include_enabled, |row| {
                    row.on_click(move |_, _, cx| {
                        let _ = click_weak
                            .update(cx, |launcher, cx| launcher.toggle_include_unstaged(cx));
                    })
                    .on_key_down(move |event: &KeyDownEvent, _, cx| {
                        if !event.keystroke.modifiers.modified()
                            && matches!(event.keystroke.key.as_str(), "enter" | "space")
                        {
                            let _ = key_weak
                                .update(cx, |launcher, cx| launcher.toggle_include_unstaged(cx));
                            cx.stop_propagation();
                        }
                    })
                })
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
                    .when_some(repository, |row, label| {
                        row.child(icon(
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
                                .tooltip(Tooltip::text(dialog.target.root().display().to_string()))
                                .child(label),
                        )
                    })
                    .child(icon(
                        "icons/git-branch.svg",
                        tokens::size::ICON_MD,
                        theme.text_secondary,
                    ))
                    .child(div().flex_1().min_w_0().truncate().child(branch))
                    .child(
                        icon_button("commit-close", "icons/x.svg", theme)
                            .track_focus(&dialog.close_focus)
                            .tab_index(0)
                            .tab_stop(true)
                            .flex_none()
                            .tooltip(Tooltip::text(tr!("common.close")))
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
                card.child(
                    div()
                        .px(px(20.0))
                        .pb(px(10.0))
                        .text_size(tokens::font::subhead())
                        .line_height(sp(16.0))
                        .text_color(theme.danger)
                        .child(error),
                )
            })
            .child(div().mx(px(8.0)).h(px(1.0)).bg(theme.border))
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
) -> Stateful<Div> {
    let foreground = if enabled {
        theme.text
    } else if active {
        theme.text_secondary
    } else {
        theme.text_ghost
    };
    let indicator = if active {
        motion::spin(icon("icons/loader-circle.svg", 15.0, theme.text_secondary))
    } else {
        icon(icon_path, 15.0, foreground).into_any_element()
    };
    let click_weak = weak.clone();
    let key_weak = weak;
    div()
        .id(id)
        .track_focus(focus)
        .when(enabled, |row| row.tab_index(0))
        .h(px(38.0))
        .w_full()
        .px(px(10.0))
        .rounded(tokens::radius::sm())
        .border_1()
        .border_color(gpui::transparent_black())
        .flex()
        .items_center()
        .gap(px(10.0))
        .when(!enabled, |row| row.cursor_default())
        .text_size(tokens::font::headline())
        .text_color(foreground)
        .focus_visible(|style| style.border_color(theme.accent))
        .when(enabled, |row| {
            row.cursor_pointer()
                .hover(|style| style.bg(theme.overlay))
                .active(|style| style.bg(theme.overlay_strong))
        })
        .child(indicator)
        .child(div().min_w_0().flex_1().truncate().child(label))
        .when_some(destination, |row, destination| {
            row.child(
                div()
                    .id("commit-push-destination")
                    .min_w_0()
                    .max_w(gpui::relative(0.5))
                    .truncate()
                    .text_size(tokens::font::subhead())
                    .text_color(theme.text_secondary)
                    .tooltip(Tooltip::text(destination.to_owned()))
                    .child(destination.to_owned()),
            )
        })
        .when_some(shortcut, |row, shortcut| {
            row.child(
                div()
                    .h(px(22.0))
                    .min_w(px(34.0))
                    .px(px(7.0))
                    .rounded(tokens::radius::xs())
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(theme.overlay_strong)
                    .text_size(tokens::font::subhead())
                    .text_color(if enabled {
                        theme.text_secondary
                    } else {
                        theme.text_ghost
                    })
                    .child(shortcut),
            )
        })
        .when(enabled, |row| {
            row.on_click(move |_, window, cx| {
                let _ = click_weak.update(cx, |launcher, cx| {
                    launcher.request_commit_action(action, window, cx)
                });
            })
            .on_key_down(move |event: &KeyDownEvent, window, cx| {
                if !event.keystroke.modifiers.modified()
                    && matches!(event.keystroke.key.as_str(), "enter" | "space")
                {
                    let _ = key_weak.update(cx, |launcher, cx| {
                        launcher.request_commit_action(action, window, cx)
                    });
                    cx.stop_propagation();
                }
            })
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
                if cwd == repository && root == repository
        ));
        for action in [CommitAction::Commit, CommitAction::CommitAndPush] {
            assert!(matches!(
                target.operation(action, "message".into(), true),
                WorkspaceOperation::ReviewCommit { cwd, repository: root, push, .. }
                    if cwd == workspace && root == repository && push == (action == CommitAction::CommitAndPush)
            ));
        }
        assert!(matches!(
            target.operation(CommitAction::Push, String::new(), false),
            WorkspaceOperation::ReviewPush { cwd, repository: root }
                if cwd == workspace && root == repository
        ));
    }

    #[test]
    fn task_commit_keeps_its_existing_include_unstaged_option() {
        let workspace = PathBuf::from("/project");
        let target = CommitTarget {
            workspace: workspace.clone(),
            repository: None,
        };
        assert!(matches!(
            target.operation(CommitAction::Commit, "message".into(), true),
            WorkspaceOperation::Commit { cwd, include_unstaged: true, push: false, .. } if cwd == workspace
        ));
    }

    #[test]
    fn groups_change_counts() {
        assert_eq!(grouped_number(0), "0");
        assert_eq!(grouped_number(2_849), "2,849");
        assert_eq!(grouped_number(1_234_567), "1,234,567");
    }
}
