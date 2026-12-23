//! Unsynchronized edits are deliberately kept in memory only.
use super::*;

impl Launcher {
    pub(crate) fn has_unsynced_work(&self) -> bool {
        self.store.pending_remote_save(&self.state)
            || !self
                .composer_draft_store
                .saved_through(self.composer_draft_save_generation)
            || self.daemon.has_pending_settings()
            || !self.path_uploads.is_empty()
            || !self.path_downloads.is_empty()
            || !self.submission_preparations.is_empty()
            || !self.promptless_runtime_starts.is_empty()
            || self
                .runtimes
                .values()
                .any(|runtime| !runtime.pending_steers.is_empty())
            || self
                .right_panel_file_editors
                .values()
                .any(|editor| editor.dirty)
            || self
                .right_panel_session_states
                .values()
                .any(|parked| parked.file_editors.values().any(|editor| editor.dirty))
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn can_close_immediately(&self) -> bool {
        self.daemon.is_remote() && !self.has_unsynced_work()
    }

    pub(crate) fn request_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.quit_check_pending || self.update_check_pending {
            return;
        }
        self.capture_and_save_current_composer_draft(cx);
        if self.daemon.is_remote() || self.child_drain.is_some() {
            if self.has_unsynced_work() {
                self.confirm_quit(Vec::new(), false, window, cx);
            } else {
                cx.quit();
            }
            return;
        }
        self.prepare_child_exit(None, window, cx);
    }

    fn prepare_child_exit(
        &mut self,
        confirmed: Option<Vec<String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use launcher_client::ChildShutdown;
        self.quit_check_pending = true;
        let daemon = self.daemon.clone();
        let handle = window.window_handle();
        // An unanswered discard prompt must not interrupt other devices.
        let inspect_only = confirmed.is_none() && self.has_unsynced_work();
        let discard = confirmed.is_some();
        let draft_generation = self.composer_draft_save_generation;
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
            let _ = handle.update(cx, |_, window, cx| {
                let _ = this.update(cx, |this, cx| {
                    this.quit_check_pending = false;
                    this.capture_and_save_current_composer_draft(cx);
                    let discard =
                        discard && draft_generation == this.composer_draft_save_generation;
                    match result {
                        Ok(ChildShutdown::Ready(reservation))
                            if discard || !this.has_unsynced_work() =>
                        {
                            reservation.commit();
                            cx.quit();
                        }
                        Ok(ChildShutdown::Ready(_)) => {
                            this.confirm_quit(Vec::new(), true, window, cx)
                        }
                        Ok(ChildShutdown::Blocked(blockers)) => {
                            if blockers.is_empty() && !this.has_unsynced_work() {
                                this.prepare_child_exit(None, window, cx);
                            } else {
                                this.confirm_quit(blockers, true, window, cx);
                            }
                        }
                        // Older children without an owner channel can only
                        // be stopped by explicit confirmation of unknown work.
                        Err(_) => {
                            this.confirm_quit(vec![tr!("quit.daemon_unknown")], false, window, cx)
                        }
                    }
                });
            });
        })
        .detach();
    }

    fn confirm_quit(
        &mut self,
        blockers: Vec<String>,
        drain: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let unsynced = self.has_unsynced_work();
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
        if unsynced {
            details.push(tr!("quit.unsynced_detail"));
        }
        self.quit_check_pending = true;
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
        let draft_generation = self.composer_draft_save_generation;
        cx.spawn(async move |this, cx| {
            let confirmed = decision.await == Ok(1);
            let _ = handle.update(cx, |_, window, cx| {
                let _ = this.update(cx, |this, cx| {
                    this.quit_check_pending = false;
                    if confirmed && draft_generation != this.composer_draft_save_generation {
                        this.request_quit(window, cx);
                    } else if confirmed && drain {
                        this.prepare_child_exit(Some(blockers), window, cx);
                    } else if confirmed {
                        cx.quit();
                    }
                });
            });
        })
        .detach();
    }
}
