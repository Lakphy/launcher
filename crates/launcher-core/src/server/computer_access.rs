//! Development Computer Use grants belong to authenticated connections. They
//! are never inferred from a client id, an IP address or a remembered login.
use super::*;
use std::time::Instant;

const INVITE_TTL: Duration = Duration::from_secs(300);

impl EventSink {
    fn computer_peer(&self) -> anyhow::Result<u64> {
        anyhow::ensure!(
            cfg!(debug_assertions) && self.hub.computer_host.is_some(),
            "Computer Use is unavailable on this host"
        );
        self.subscriber_id
            .context("Computer Use requires an active connection")
    }

    pub(crate) fn authorize_computer(&self, credential: Uuid) -> anyhow::Result<()> {
        let id = self.computer_peer()?;
        let mut state = self.hub.state.lock();
        let host = self
            .hub
            .computer_host
            .is_some_and(|key| bool::from(key.as_bytes().ct_eq(credential.as_bytes())));
        let invited = state.computer_invite.is_some_and(|(key, expires)| {
            expires > Instant::now() && bool::from(key.as_bytes().ct_eq(credential.as_bytes()))
        });
        anyhow::ensure!(
            host || invited,
            "Computer Use authorization is invalid or expired"
        );
        let peer = state
            .subscribers
            .get_mut(&id)
            .context("connection closed")?;
        peer.computer_host |= host;
        peer.computer_access = true;
        if invited {
            state.computer_invite = None;
        }
        Ok(())
    }

    pub(crate) fn require_computer(&self, host: bool) -> anyhow::Result<()> {
        let id = self.computer_peer()?;
        anyhow::ensure!(
            self.hub
                .state
                .lock()
                .subscribers
                .get(&id)
                .is_some_and(|p| p.computer_access && (!host || p.computer_host)),
            "Host authorization required for Computer Use"
        );
        Ok(())
    }

    pub(crate) fn invite_computer(&self) -> anyhow::Result<Uuid> {
        self.require_computer(true)?;
        let key = Uuid::new_v4();
        self.hub.state.lock().computer_invite = Some((key, Instant::now() + INVITE_TTL));
        Ok(key)
    }

    pub(crate) fn revoke_computer(&self) {
        // This is connection state, never a task event or a replay entry.
        // Notify invited peers even if they have no preview open.
        let revoked = serde_json::to_string(&ServerMessage::Event(SequencedEvent {
            session_id: Uuid::nil(),
            runtime_id: Uuid::nil(),
            epoch: self.hub.epoch,
            sequence: 0,
            event: WireDriverEvent::new(
                "computerUseUpdated",
                serde_json::json!({
                    "accessRevoked": true
                }),
            ),
        }))
        .map(Utf8Bytes::from)
        .ok();
        let mut state = self.hub.state.lock();
        state.computer_invite = None;
        state.subscribers.retain(|_, peer| {
            let guest = peer.computer_access && !peer.computer_host;
            peer.computer_access = peer.computer_host;
            peer.computer_previews.clear();
            !guest
                || revoked
                    .as_ref()
                    .is_some_and(|text| peer.enqueue(text.clone()))
        });
    }

    pub(crate) fn watch_computer(&self, watching: bool) -> anyhow::Result<()> {
        let id = self.computer_peer()?;
        let mut state = self.hub.state.lock();
        let target = (self.session_id, self.runtime_id);
        if watching {
            anyhow::ensure!(
                state.active_runtimes.get(&self.session_id) == Some(&self.runtime_id),
                "runtime changed"
            );
        }
        let peer = state
            .subscribers
            .get_mut(&id)
            .context("connection closed")?;
        if watching {
            anyhow::ensure!(
                peer.computer_access,
                "Computer Use preview requires host authorization"
            );
            peer.computer_previews.insert(target);
        } else {
            peer.computer_previews.remove(&target);
        }
        Ok(())
    }

    pub(crate) fn computer_exited(&self, id: Uuid, rid: Uuid, interrupted: bool) {
        if interrupted {
            let _ = self.hub.emit(
                id,
                rid,
                WireDriverEvent::new(
                    "turnFinished",
                    serde_json::json!({
                        "success": false, "interrupted": true, "summary": null,
                    }),
                ),
            );
        }
        let _ = self.hub.emit(
            id,
            rid,
            WireDriverEvent::new("processExited", serde_json::Value::Null),
        );
        self.hub.end_runtime(id, Some(rid));
    }
}

impl Hub {
    pub(super) fn publish_computer_preview(
        &self,
        session_id: Uuid,
        runtime_id: Uuid,
        event: WireDriverEvent,
    ) -> anyhow::Result<()> {
        let watching = |peer: &Outbox| {
            peer.computer_access && peer.computer_previews.contains(&(session_id, runtime_id))
        };
        if self.computer_host.is_none() || !self.state.lock().subscribers.values().any(watching) {
            return Ok(());
        }
        // Sequence zero is ephemeral. Never put screenshots in the provider
        // journal, task projection, response cache, or reconnect cursor.
        let frame = serde_json::to_string(&ServerMessage::Event(SequencedEvent {
            session_id,
            runtime_id,
            event,
            epoch: self.epoch,
            sequence: 0,
        }))?;
        if frame.len() <= MAX_WIRE_MESSAGE_BYTES {
            let text: Utf8Bytes = frame.into();
            // Re-check after the potentially large frame was encoded off-lock.
            let mut state = self.state.lock();
            if state.active_runtimes.get(&session_id) == Some(&runtime_id) {
                state
                    .subscribers
                    .retain(|_, peer| !watching(peer) || peer.enqueue(text.clone()));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invitations_are_one_use_and_screenshots_are_never_replayed() -> anyhow::Result<()> {
        let key = Uuid::new_v4();
        let hub = Arc::new(Hub {
            computer_host: Some(key),
            ..Hub::default()
        });
        let sid = Uuid::new_v4();
        let rid = Uuid::new_v4();
        hub.begin_runtime(sid, rid, None);
        let connect = || {
            let (out, rx) = Outbox::bounded(16);
            let (peer, replay) = hub.subscribe(&[], out);
            assert!(replay.is_empty());
            let mut sink = hub.event_sink(sid, rid);
            sink.subscriber_id = Some(peer);
            (sink, rx)
        };
        let (host, host_rx) = connect();
        if !cfg!(debug_assertions) {
            assert!(host.authorize_computer(key).is_err());
            return Ok(());
        }
        host.authorize_computer(key)?;
        let (watcher, rx) = connect();
        let (other, other_rx) = connect();
        let invite = host.invite_computer()?;
        watcher.authorize_computer(invite)?;
        assert!(watcher.invite_computer().is_err());
        assert!(other.authorize_computer(invite).is_err());
        assert!(other.watch_computer(true).is_err());
        watcher.watch_computer(true)?;
        let send = || host.send(WireDriverEvent::new("computerUseUpdated", "preview".into()));
        send()?;
        assert!(rx.try_recv().is_ok());
        assert!(other_rx.is_empty() && host_rx.is_empty());
        assert_eq!(host.next_cursor().unwrap().sequence, 1);
        let (_late, late_rx) = connect();
        assert!(late_rx.is_empty());
        watcher.watch_computer(false)?;
        send()?;
        assert!(rx.is_empty());
        watcher.watch_computer(true)?;
        host.revoke_computer();
        let notification = rx.try_recv().unwrap();
        let notice: serde_json::Value = serde_json::from_str(notification.text.as_str())?;
        assert_eq!(notice["sequence"], 0);
        assert_eq!(notice["event"]["payload"]["accessRevoked"], true);
        assert!(other_rx.is_empty() && host_rx.is_empty());
        send()?;
        assert!(rx.is_empty());
        assert!(watcher.require_computer(false).is_err());
        Ok(())
    }
}
