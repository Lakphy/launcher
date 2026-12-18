//! A queued draft can miss both the UI debounce timer and a busy daemon.
//! Prepare a manual recovery copy while the last RPC is still outstanding.
//! Only local daemons permit storing any of that content on this desktop.

use super::*;
use smol::channel::{Sender, bounded};
use std::time::Duration;

pub(super) struct Quit {
    reply: Sender<io::Result<()>>,
    prepare: Option<Sender<io::Result<()>>>,
    recovery: Option<PathBuf>,
}

impl ComposerDraftStore {
    /// Start the work in the quit hook. Dropping its waiter, even before
    /// the first poll, must not cancel submission or recovery.
    pub fn flush_on_quit(
        &self,
        drafts: ComposerDrafts,
        generation: u64,
    ) -> impl Future<Output = io::Result<()>> + use<> {
        let (reply, response) = bounded(1);
        let (prepare, prepared) = bounded(1);
        let quit = Quit {
            reply,
            prepare: Some(prepare),
            recovery: None,
        };
        let store = self.clone();
        let deadline = smol::Timer::after(Duration::from_millis(100));
        // Neither an unanswered RPC nor a saturated blocking pool should
        // prevent the independent local recovery writer from running.
        let submitted = quit_worker(move || store.submit(Arc::new(drafts), generation, Some(quit)));
        async move {
            let result = smol::future::race(
                async {
                    submitted.await?;
                    response
                        .recv()
                        .await
                        .map_err(|_| io::Error::other("draft writer stopped"))?
                },
                async {
                    deadline.await;
                    Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "draft save not acknowledged before quit",
                    ))
                },
            )
            .await;
            // A fast ACK needs no backup. If it raced publication, wait for
            // the worker to finish cleaning up the provisional file.
            if let Ok(recovery) = prepared.recv().await
                && result.is_err()
            {
                recovery?;
            }
            result
        }
    }
}

impl Quit {
    pub(super) fn start_recovery(
        &mut self,
        store: &ComposerDraftStore,
        current: &ComposerDraftSaveState,
        drafts: Arc<ComposerDrafts>,
        generation: u64,
    ) {
        let Some(ready) = self.prepare.take() else {
            return;
        };
        let Some(directory) = store.recovery_directory.clone() else {
            return;
        };
        if (drafts.new_sessions.is_empty() && drafts.sessions.is_empty())
            || (current.unconfirmed.is_empty() && current.snapshot == drafts)
        {
            return;
        }
        let state = store.save_state.clone();
        drop(quit_worker(move || {
            // Allow quick acknowledgements to skip the disk entirely, but
            // don't spend the first half of GPUI's 200ms window waiting.
            std::thread::sleep(Duration::from_millis(5));
            let _ = ready.try_send(prepare_recovery(&state, &drafts, generation, &directory));
            Ok(())
        }));
    }

    pub(super) fn complete(self, result: io::Result<()>, saved: bool) {
        if saved && let Some(path) = self.recovery {
            remove_recovery(path);
        }
        let _ = self.reply.try_send(result);
    }
}

fn prepare_recovery(
    shared: &Mutex<ComposerDraftSaveState>,
    drafts: &ComposerDrafts,
    generation: u64,
    directory: &Path,
) -> io::Result<()> {
    // Never auto-replay this file. A late ACK or another client might
    // already have changed or consumed the draft when the desktop restarts.
    let mut recovery = ComposerDrafts::default();
    let mut state = shared.lock();
    if state.acknowledged >= generation || state.requested != generation {
        return Ok(());
    }
    for key in draft_keys(drafts) {
        if let Some(draft) = drafts.get(key)
            && (state.unconfirmed.contains_key(&key) || state.snapshot.get(key) != Some(draft))
        {
            recovery.set(key, draft.clone());
        }
    }
    if recovery.sessions.is_empty() && recovery.new_sessions.is_empty() {
        return Ok(());
    }
    let path = directory.join(format!("{}.json", Uuid::new_v4()));
    // Give a late ACK a chance to remove even a copy still in sync_all.
    if let Some(quit) = &mut state.quit {
        quit.recovery = Some(path.clone());
    }
    drop(state);
    write_quit_recovery(&path, &recovery)?;
    if shared.lock().acknowledged >= generation {
        // The writer may have tried to remove it before publication.
        remove_recovery(path);
    } else {
        launcher_diagnostics::Event::new("draft.recovery_saved").emit();
    }
    Ok(())
}

fn remove_recovery(path: PathBuf) {
    if let Err(error) = fs::remove_file(path)
        && error.kind() != io::ErrorKind::NotFound
    {
        launcher_diagnostics::failed("draft.recovery_cleanup_failed", &error);
    }
}
