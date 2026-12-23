//! Best effort final submission. Never stage conversation content on the device.
use super::*;
use std::time::Duration;

pub(super) struct Quit(smol::channel::Sender<io::Result<()>>);

impl ComposerDraftStore {
    /// Start before the first poll: GPUI may stop waiting during shutdown.
    pub fn flush_on_quit(
        &self,
        drafts: ComposerDrafts,
        generation: u64,
    ) -> impl Future<Output = io::Result<()>> + use<> {
        let (reply, response) = smol::channel::bounded(1);
        let store = self.clone();
        let deadline = smol::Timer::after(Duration::from_millis(100));
        let submitted =
            quit_worker(move || store.submit(Arc::new(drafts), generation, Some(Quit(reply))));
        async move {
            smol::future::race(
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
            .await
        }
    }
}

impl Quit {
    pub(super) fn complete(self, result: io::Result<()>) {
        let _ = self.0.try_send(result);
    }
}
