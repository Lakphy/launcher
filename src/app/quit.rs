//! All workbenches participate in quitting or updating the application.
//! Managing an individual service still checks just its own workbench.
use super::*;
use launcher_client::{ChildShutdown, DaemonSupervisor, profiles::ServerKey};
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct ExitState {
    pub(super) checking: bool,
    pub(super) child_drain: Option<launcher_client::ChildDrain>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Revision {
    drafts: u64,
    editors: u64,
    writes: u64,
}

#[derive(Default)]
pub(super) struct ExitPlan {
    pending: BTreeMap<ServerKey, Revision>,
    pub(super) child: Option<DaemonSupervisor>,
}

impl ExitPlan {
    pub(super) fn include(
        &mut self,
        server: &server::ServerContext,
        view_pending: bool,
        editors: u64,
    ) {
        if server.key() == ServerKey::LOCAL && !server.daemon.is_remote() {
            self.child = Some(server.daemon.clone());
        }
        if view_pending || server.has_unsynced_work() {
            self.pending.insert(
                server.key(),
                Revision {
                    drafts: server.composer_draft_save_generation,
                    editors,
                    writes: server.write_generation,
                },
            );
        }
    }

    pub(super) fn pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// A completed write may leave the set during a prompt. New work in
    /// any window needs its own decision.
    fn covers(&self, newer: &Self) -> bool {
        newer
            .pending
            .iter()
            .all(|(key, revision)| self.pending.get(key) == Some(revision))
    }
}

impl Launcher {
    fn view_pending(&self) -> bool {
        self.editor_activity.pending()
            || !self.path_downloads.is_empty()
            || self
                .right_panel_file_editors
                .values()
                .any(|editor| editor.dirty)
            || self
                .right_panel_session_states
                .values()
                .any(|parked| parked.file_editors.values().any(|editor| editor.dirty))
    }

    pub(crate) fn has_unsynced_work(&self) -> bool {
        self.server.has_unsynced_work() || self.view_pending()
    }

    fn add_to_exit_plan(&mut self, plan: &mut ExitPlan, cx: &mut Context<Self>) {
        self.capture_and_save_current_composer_draft(cx);
        plan.include(
            &self.server,
            self.view_pending(),
            self.editor_activity.generation(),
        );
    }

    pub(super) fn exit_plan(&mut self, cx: &mut Context<Self>) -> ExitPlan {
        let mut plan = ExitPlan::default();
        self.add_to_exit_plan(&mut plan, cx);
        let others = cx
            .global::<Desktop>()
            .servers
            .iter()
            .filter(|(key, _)| *key != self.server.key())
            .map(|(_, view)| view.root.clone())
            .collect::<Vec<_>>();
        for root in others {
            root.update(cx, |this, cx| this.add_to_exit_plan(&mut plan, cx));
        }
        plan
    }

    /// Explicit GPUI remove_window bypasses the native should-close hook.
    pub(super) fn close_workbench(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(not(target_os = "macos"))]
        if !self.should_close(window, cx) {
            return;
        }
        #[cfg(target_os = "macos")]
        let _ = cx;
        crate::platform::hide_window(window);
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn should_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if cx.global::<Desktop>().exit.checking {
            return false;
        }
        self.capture_and_save_current_composer_draft(cx);
        if self.server.daemon.is_remote() && !self.has_unsynced_work() {
            return true;
        }
        if cx.global::<Desktop>().servers.iter().count() > 1 {
            // Preserve an owned child or dirty editor until an explicit app quit.
            window.minimize_window();
        } else {
            self.request_quit(window, cx);
        }
        false
    }

    pub(crate) fn request_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if cx.global::<Desktop>().exit.checking {
            return;
        }
        let plan = self.exit_plan(cx);
        if plan.child.is_some() && cx.global::<Desktop>().exit.child_drain.is_none() {
            self.prepare_child_exit(plan, None, window, cx);
        } else if plan.pending() {
            self.confirm_quit(plan, Vec::new(), false, window, cx);
        } else {
            cx.quit();
        }
    }

    fn prepare_child_exit(
        &mut self,
        plan: ExitPlan,
        confirmed: Option<Vec<String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.global_mut::<Desktop>().exit.checking = true;
        let daemon = plan.child.clone().expect("owned child");
        let handle = window.window_handle();
        // An unanswered discard prompt must not interrupt other devices.
        let inspect_only = confirmed.is_none() && plan.pending();
        let discard = confirmed.is_some();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    if inspect_only {
                        daemon.child_blockers().map(ChildShutdown::Blocked)
                    } else {
                        daemon.drain_child(confirmed.as_deref().unwrap_or_default())
                    }
                })
                .await;
            cx.update(|cx| cx.global_mut::<Desktop>().exit.checking = false);
            let _ = handle.update(cx, |_, window, cx| {
                let _ = this.update(cx, |this, cx| {
                    let current = this.exit_plan(cx);
                    match result {
                        Ok(ChildShutdown::Ready(reservation))
                            if !current.pending() || (discard && plan.covers(&current)) =>
                        {
                            reservation.commit();
                            cx.quit();
                        }
                        Ok(ChildShutdown::Ready(reservation)) => {
                            drop(reservation);
                            this.confirm_quit(current, Vec::new(), true, window, cx)
                        }
                        Ok(ChildShutdown::Blocked(blockers)) => {
                            if blockers.is_empty() && !current.pending() {
                                this.prepare_child_exit(current, None, window, cx);
                            } else {
                                this.confirm_quit(current, blockers, true, window, cx);
                            }
                        }
                        Err(_) => this.confirm_quit(
                            current,
                            vec![tr!("quit.daemon_unknown")],
                            false,
                            window,
                            cx,
                        ),
                    }
                });
            });
        })
        .detach();
    }

    fn confirm_quit(
        &mut self,
        plan: ExitPlan,
        blockers: Vec<String>,
        drain: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let title = if blockers.is_empty() {
            tr!("quit.unsynced")
        } else {
            tr!("quit.daemon_busy")
        };
        let mut details = Vec::new();
        if !blockers.is_empty() {
            details.push(tr!("quit.daemon_busy_detail"));
            details.push(blockers.join(", "));
        }
        if plan.pending() {
            details.push(tr!("quit.unsynced_detail"));
            let servers = &cx.global::<Desktop>().servers;
            if servers.iter().count() > 1 {
                details.extend(
                    plan.pending
                        .keys()
                        .filter_map(|key| servers.get(*key).map(|view| view.label.clone())),
                );
            }
        }
        cx.global_mut::<Desktop>().exit.checking = true;
        let decision = window.prompt(
            gpui::PromptLevel::Warning,
            &title,
            Some(&details.join("\n")),
            &[
                gpui::PromptButton::cancel(tr!("common.cancel")),
                gpui::PromptButton::new(tr!("quit.discard")),
            ],
            cx,
        );
        let handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            let confirmed = decision.await == Ok(1);
            cx.update(|cx| cx.global_mut::<Desktop>().exit.checking = false);
            if confirmed {
                let _ = handle.update(cx, |_, window, cx| {
                    let _ = this.update(cx, |this, cx| {
                        let current = this.exit_plan(cx);
                        if !plan.covers(&current) {
                            this.request_quit(window, cx);
                        } else if drain {
                            this.prepare_child_exit(current, Some(blockers), window, cx);
                        } else {
                            cx.quit();
                        }
                    });
                });
            }
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discard_consent_expires_on_a_new_background_edit_or_writer() {
        let host = ServerKey::new();
        let mut confirmed = ExitPlan::default();
        let mut current = ExitPlan::default();
        let revision = Revision {
            drafts: 1,
            editors: 1,
            writes: 1,
        };
        confirmed.pending.insert(host, revision);
        assert!(confirmed.covers(&current));
        current.pending.insert(host, revision);
        assert!(confirmed.covers(&current));
        for newer in [
            Revision {
                drafts: 2,
                ..revision
            },
            Revision {
                editors: 2,
                ..revision
            },
            Revision {
                writes: 2,
                ..revision
            },
        ] {
            current.pending.insert(host, newer);
            assert!(!confirmed.covers(&current));
        }
        current.pending.clear();
        current.pending.insert(ServerKey::LOCAL, revision);
        assert!(!confirmed.covers(&current));
    }
}
