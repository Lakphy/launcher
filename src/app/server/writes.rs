//! Pair every write and receipt with the state which produced it. The view
//! never receives a task writer it could use with another server's catalog.
use super::*;
use std::io;

impl ServerContext {
    pub(in crate::app) fn note_write(&mut self) {
        self.write_generation = self.write_generation.saturating_add(1);
    }

    pub(in crate::app) fn save_tasks(&mut self) -> io::Result<()> {
        self.note_write();
        self.last_stream_save = Instant::now();
        self.store.save_tasks(&self.state)?;
        self.stream_state_dirty = false;
        Ok(())
    }

    pub(in crate::app) fn poll_saves(&mut self) -> io::Result<()> {
        self.store.poll_saves(&mut self.state)
    }

    pub(in crate::app) fn save_retry_delay(&self) -> Option<Duration> {
        self.store.save_retry_delay()
    }

    pub(in crate::app) fn queue_removal(&mut self, id: Uuid) -> io::Result<()> {
        self.note_write();
        self.runtime_attach_pending.remove(&id);
        self.session_hydrations.remove(&id);
        self.store.remove_session(id)
    }

    pub(in crate::app) fn flush_tasks(&self) -> impl Future<Output = io::Result<()>> + use<> {
        self.store.flush_on_quit(&self.state)
    }

    pub(in crate::app) fn save_settings(&mut self) -> anyhow::Result<()> {
        self.note_write();
        self.daemon
            .update_settings(self.state.daemon_settings())
            .inspect_err(|_| {
                self.state.apply_daemon_settings(self.daemon.settings());
            })
    }

    pub(in crate::app) fn next_draft_generation(&mut self) -> u64 {
        self.composer_draft_save_generation = self.composer_draft_save_generation.saturating_add(1);
        self.composer_draft_save_generation
    }

    /// Take an immutable snapshot only after debounce. The returned work
    /// owns the destination and may run on a background executor.
    pub(in crate::app) fn draft_write(&self) -> impl FnOnce() -> io::Result<()> + Send + use<> {
        let store = self.composer_draft_store.clone();
        let drafts = self.composer_drafts.clone();
        let generation = self.composer_draft_save_generation;
        move || store.save(drafts, generation)
    }

    pub(in crate::app) fn flush_drafts(&mut self) -> impl Future<Output = io::Result<()>> + use<> {
        let generation = self.next_draft_generation();
        self.composer_draft_store
            .flush_on_quit(self.composer_drafts.clone(), generation)
    }

    /// Each writer has its own quit deadline. Start all fences before
    /// awaiting any of them, including when a different host is offline.
    pub(in crate::app) fn flush_on_quit(&mut self) -> impl Future<Output = ()> + use<> {
        let drafts = self.flush_drafts();
        let tasks = self.flush_tasks();
        let settings = self.daemon.flush_settings_on_quit();
        async move {
            let (drafts, tasks, settings) = futures::join!(drafts, tasks, settings);
            if let Err(error) = drafts {
                launcher_diagnostics::failed("draft.save_failed", &error);
            }
            if let Err(error) = tasks {
                launcher_diagnostics::failed("state.save_failed", &error);
            }
            if let Err(error) = settings {
                launcher_diagnostics::failed("settings.save_failed", error.root_cause());
            }
        }
    }

    pub(in crate::app) fn has_unsynced_work(&self) -> bool {
        self.store.pending_remote_save(&self.state)
            || !self
                .composer_draft_store
                .saved_through(self.composer_draft_save_generation)
            || self.daemon.has_pending_settings()
            || self.git.busy()
            || !self.path_uploads.is_empty()
            || !self.submission_preparations.is_empty()
            || !self.response_fork_preparations.is_empty()
            || !self.promptless_runtime_starts.is_empty()
            || self
                .runtimes
                .values()
                .any(|runtime| !runtime.pending_steers.is_empty())
    }
}
