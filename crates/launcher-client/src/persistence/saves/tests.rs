//! A scripted v9 peer controls exactly when the desktop sees each reply.
use super::*;
use crate::{ClientMessage, Request, ResponseOutcome, RpcError, ServerMessage};
use crossbeam_channel::{Receiver, Sender, bounded};
use std::net::TcpListener;

const WAIT: Duration = Duration::from_secs(5);

struct Peer {
    directory: PathBuf,
    requests: Receiver<Request>,
    replies: Sender<Option<ResponseOutcome>>,
    wake: smol::channel::Receiver<()>,
}

impl Peer {
    fn next(&self) -> Request {
        let request = self.requests.recv_timeout(WAIT).unwrap();
        assert!(
            !request.request_id.is_nil(),
            "the writer must wait for an RPC response"
        );
        request
    }

    fn answer(&self, response: ResponseOutcome) {
        self.replies.send(Some(response)).unwrap();
        self.wait_for_writer();
    }

    fn wait_for_writer(&self) {
        wait_for_wake(&self.wake);
    }

    fn ack(&self) {
        self.answer(ResponseOutcome::Ok {
            payload: ResponsePayload::Ack,
        });
    }
}

fn wait_for_wake(wake: &smol::channel::Receiver<()>) {
    smol::block_on(smol::future::race(
        async { wake.recv().await.unwrap() },
        async {
            smol::Timer::after(WAIT).await;
            panic!("no writer wake")
        },
    ));
}

fn with_peer(compact: bool, test: impl FnOnce(&mut StateStore, &Peer, &mut PersistedState)) {
    with_capabilities(compact, false, test);
}

fn with_capabilities(
    compact: bool,
    conditional_drafts: bool,
    test: impl FnOnce(&mut StateStore, &Peer, &mut PersistedState),
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let (tx, requests) = bounded(1);
    let (replies, rx) = bounded(1);
    let (wake_tx, wake) = smol::channel::bounded(1);
    let server = std::thread::spawn(move || {
        let epoch = Uuid::new_v4();
        'connections: loop {
            let (tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(WAIT)).unwrap();
            let mut socket = tungstenite::accept(tcp).unwrap();
            let hello = socket.read().unwrap();
            assert!(matches!(
                serde_json::from_str::<ClientMessage>(hello.to_text().unwrap()).unwrap(),
                ClientMessage::Hello { .. }
            ));
            let mut capabilities = Vec::new();
            if compact {
                capabilities.push("compactTaskAck");
            }
            if conditional_drafts {
                capabilities.push("conditionalDrafts");
            }
            let hello = serde_json::json!({
                "type": "hello", "protocolVersion": 9, "daemonVersion": "test",
                "epoch": epoch, "capabilities": capabilities
            });
            socket
                .send(tungstenite::Message::text(hello.to_string()))
                .unwrap();
            while let Ok(message) = socket.read() {
                if message.is_close() {
                    break;
                }
                let ClientMessage::Request(request) =
                    serde_json::from_str(message.to_text().unwrap()).unwrap()
                else {
                    break;
                };
                let request_id = request.request_id;
                let outcome = if matches!(request.command, Command::GetSettings) {
                    ResponseOutcome::Ok {
                        payload: ResponsePayload::Settings {
                            settings: DaemonSettings::default(),
                        },
                    }
                } else {
                    if tx.send(request).is_err() {
                        break;
                    }
                    let Ok(response) = rx.recv_timeout(WAIT) else {
                        break;
                    };
                    let Some(response) = response else {
                        continue 'connections;
                    };
                    response
                };
                socket
                    .send(tungstenite::Message::text(
                        serde_json::to_string(&ServerMessage::Response {
                            request_id,
                            outcome,
                        })
                        .unwrap(),
                    ))
                    .unwrap();
            }
            break;
        }
    });
    let temp = std::env::temp_dir().join(format!("launcher-writer-{}", Uuid::new_v4()));
    fs::create_dir(&temp).unwrap();
    {
        let daemon = DaemonSupervisor::connect(&address, "test-token".into()).unwrap();
        let mut store = StateStore::remote(daemon);
        store.set_save_wake(wake_tx);
        let mut state = PersistedState::fresh(temp.clone());
        let id = state.sessions[0].id;
        state.session_mut(id).unwrap().begin_turn("question");
        let peer = Peer {
            directory: temp.clone(),
            requests,
            replies,
            wake,
        };
        test(&mut store, &peer, &mut state);
    }
    server.join().unwrap();
    fs::remove_dir_all(temp).unwrap();
}

#[test]
fn saves_are_serial_coalesced_and_fenced_by_session_generation() {
    with_peer(true, |store, peer, state| {
        let id = state.sessions[0].id;
        let mut another = state.new_session(state.projects[0].id, ProviderKind::Codex);
        another.begin_turn("another task");
        let other_id = another.id;
        state.push_session(another);
        let before = Instant::now();
        // A failed initial load leaves edits staged; only a successful catalog
        // read enables sending the snapshot.
        assert_eq!(
            store.save_tasks(state).unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        assert!(store.protect_catalog(state, before, true).contains(&id));
        store.poll_saves(state).unwrap();
        let Command::SaveTaskState {
            sessions,
            compact_ack,
            live_session_ids,
            ..
        } = peer.next().command
        else {
            panic!("expected a save")
        };
        assert_eq!(compact_ack, Some(true));
        assert!(live_session_ids.is_empty());
        assert_eq!(sessions.len(), 2);
        for n in 1..=40 {
            state.session_mut(id).unwrap().title = format!("title {n}");
            store.save_tasks(state).unwrap();
        }
        assert!(peer.requests.is_empty());
        peer.ack();
        store.poll_saves(state).unwrap();
        assert!(state.dirty_sessions.versions.contains_key(&id));
        assert!(!state.dirty_sessions.versions.contains_key(&other_id));
        let Command::SaveTaskState { sessions, .. } = peer.next().command else {
            panic!()
        };
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].title, "title 40");
        peer.ack();
        store.poll_saves(state).unwrap();
        assert!(state.dirty_sessions.versions.is_empty());
        assert!(store.protect_catalog(state, before, false).contains(&id));
        assert!(
            store
                .protect_catalog(state, Instant::now() + WAIT, false)
                .is_empty()
        );
    });
}

#[test]
fn acknowledged_sessions_and_device_only_quit_send_no_empty_patch() {
    with_peer(true, |store, peer, state| {
        store.protect_catalog(state, Instant::now(), true);
        store.save_tasks(state).unwrap();
        assert!(matches!(peer.next().command, Command::SaveTaskState { .. }));
        peer.ack();
        store.poll_saves(state).unwrap();
        store.save_tasks(state).unwrap();
        assert!(!store.pending_remote_save(state));
        smol::block_on(store.finish_saves(state)).unwrap();
        assert!(peer.requests.is_empty());
    });
}

#[test]
fn delayed_host_ack_does_not_block_a_sibling_with_the_same_ids_or_device_saves() {
    with_peer(true, |a, peer_a, state_a| {
        with_peer(true, |b, peer_b, state_b| {
            // Reuse all project, session and dirty-generation IDs.
            *state_b = state_a.clone();
            let id = state_a.sessions[0].id;
            state_a.session_mut(id).unwrap().title = "on A".into();
            state_b.session_mut(id).unwrap().title = "on B".into();
            for (store, peer, state, title) in [
                (&mut *a, peer_a, &*state_a, "on A"),
                (&mut *b, peer_b, &*state_b, "on B"),
            ] {
                store.protect_catalog(state, Instant::now(), true);
                store.save_tasks(state).unwrap();
                let Command::SaveTaskState { sessions, .. } = peer.next().command else {
                    panic!("expected a save")
                };
                assert_eq!(sessions.len(), 1);
                assert_eq!(sessions[0].id, id);
                assert_eq!(sessions[0].title, title);
            }
            peer_b.ack();
            b.poll_saves(state_b).unwrap();
            assert!(!b.pending_remote_save(state_b));
            assert!(a.pending_remote_save(state_a));

            let settings = peer_a.directory.join("app.json");
            let layout = peer_a.directory.join("state.json");
            let (mut writer, mut device) = DeviceStore::open_at(settings.clone(), layout.clone());
            let (wake_tx, wake) = smol::channel::bounded(1);
            writer.set_save_wake(wake_tx);
            device.sidebar_width = 418.;
            writer.save(&device).unwrap();
            wait_for_wake(&wake);
            writer.poll_saves(&device).unwrap();
            drop(writer);

            peer_a.answer(ResponseOutcome::Error {
                error: RpcError {
                    message: "disk full".into(),
                },
            });
            assert!(a.poll_saves(state_a).is_err());
            assert!(a.save_retry_delay().is_some());
            assert!(b.save_retry_delay().is_none());
            assert!(state_a.dirty_sessions.versions.contains_key(&id));
            assert!(state_b.dirty_sessions.versions.is_empty());
            smol::block_on(b.finish_saves(state_b)).unwrap();
            assert!(peer_b.requests.is_empty());
            assert_eq!(DeviceStore::open_at(settings, layout).1, device);
        });
    });
}

#[test]
fn failed_save_stays_dirty_and_retries_latest_on_reconnection_to_legacy_peer() {
    with_peer(false, |store, peer, state| {
        let id = state.sessions[0].id;
        store.protect_catalog(state, Instant::now(), true);
        store.save_tasks(state).unwrap();
        assert!(matches!(
            peer.next().command,
            Command::SaveTaskState {
                compact_ack: None,
                ..
            }
        ));
        peer.answer(ResponseOutcome::Error {
            error: RpcError {
                message: "disk full".into(),
            },
        });
        assert!(store.poll_saves(state).is_err());
        assert!(store.save_retry_delay().is_some());
        assert!(state.dirty_sessions.versions.contains_key(&id));
        state.session_mut(id).unwrap().title = "latest".into();
        store.protect_catalog(state, Instant::now(), true);
        store.poll_saves(state).unwrap();
        let Command::SaveTaskState { sessions, .. } = peer.next().command else {
            panic!()
        };
        assert_eq!(sessions[0].title, "latest");
        peer.answer(ResponseOutcome::Ok {
            payload: ResponsePayload::TaskStateSaved { sessions },
        });
        store.poll_saves(state).unwrap();
        assert!(state.dirty_sessions.versions.is_empty());
        assert!(store.save_retry_delay().is_none());
    });
}

#[test]
fn quit_flush_has_a_deadline_and_follows_the_in_flight_write() {
    with_peer(true, |store, peer, state| {
        store.protect_catalog(state, Instant::now(), true);
        store.save_tasks(state).unwrap();
        let _ = peer.next();
        state.session_mut(state.sessions[0].id).unwrap().title = "final".into();
        let result = smol::block_on(store.flush_on_quit(state));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(peer.requests.is_empty());
        peer.ack();
        let Command::SaveTaskState { sessions, .. } = peer.next().command else {
            panic!()
        };
        assert_eq!(sessions[0].title, "final");
        peer.ack();
    });
}

#[test]
fn quitting_before_the_catalog_arrives_sends_no_remote_changes() {
    with_peer(true, |store, peer, state| {
        let empty = PersistedState::empty();
        store.save_tasks(&empty).unwrap();
        assert!(!store.pending_remote_save(&empty));
        state.unread_sessions.insert(state.sessions[0].id);
        smol::block_on(store.finish_saves(state)).unwrap();
        assert!(peer.requests.is_empty());
        assert!(fs::read_dir(&peer.directory).unwrap().next().is_none());
    });
}

#[test]
fn queued_input_survives_a_stalled_writer_until_the_final_ack() {
    with_peer(true, |store, peer, state| {
        store.protect_catalog(state, Instant::now(), true);
        store.save_tasks(state).unwrap();
        let _ = peer.next();
        let id = state.sessions[0].id;
        let message = launcher_protocol::model::QueuedMessage::new("last follow-up");
        state
            .session_mut(id)
            .unwrap()
            .queued_messages
            .push(message.clone());
        let path = peer.directory.join("input-recovery").join("queue.json");
        let flushed = store.finish_saves(state);
        assert!(!path.exists());
        peer.ack();
        let Command::SaveTaskState { sessions, .. } = peer.next().command else {
            panic!()
        };
        assert_eq!(sessions[0].queued_messages[0].id, message.id);
        assert!(!path.exists());
        peer.answer(ResponseOutcome::Ok {
            payload: ResponsePayload::TaskStateSaved { sessions },
        });
        smol::block_on(flushed).unwrap();
        assert!(!path.exists());
    });
}

#[test]
fn a_merge_that_omits_our_queue_fails_without_a_manual_copy() {
    with_peer(true, |store, peer, state| {
        store.protect_catalog(state, Instant::now(), true);
        state.sessions[0]
            .queued_messages
            .push(launcher_protocol::model::QueuedMessage::new("unconfirmed"));
        let path = peer.directory.join("input-recovery").join("queue.json");
        let flushed = store.finish_saves(state);
        assert!(matches!(
            peer.next().command,
            Command::SaveTaskState {
                compact_ack: None,
                ..
            }
        ));
        peer.answer(ResponseOutcome::Ok {
            payload: ResponsePayload::TaskStateSaved { sessions: vec![] },
        });
        assert!(smol::block_on(flushed).is_err());
        assert!(!path.exists());
    });
}

#[test]
fn external_daemon_never_creates_a_desktop_input_copy() {
    with_peer(true, |store, peer, state| {
        assert!(store.daemon.is_remote());
        state.sessions[0]
            .queued_messages
            .push(launcher_protocol::model::QueuedMessage::new(
                "external queue",
            ));
        smol::block_on(store.finish_saves(state)).unwrap();
        assert!(!peer.directory.join("input-recovery").exists());
    });
}

#[test]
fn interrupted_socket_keeps_dirty_content_until_the_replacement_connection_acknowledges() {
    with_peer(true, |store, peer, state| {
        let clients = store.daemon.subscribe_clients();
        let original = clients.recv_timeout(WAIT).unwrap();
        let id = state.sessions[0].id;
        store.protect_catalog(state, Instant::now(), true);
        store.save_tasks(state).unwrap();
        let _ = peer.next();
        // Drop the actual socket after reading the request, before the ACK.
        peer.replies.send(None).unwrap();
        peer.wait_for_writer();
        assert!(store.poll_saves(state).is_err());
        assert!(state.dirty_sessions.versions.contains_key(&id));
        state.session_mut(id).unwrap().title = "edited offline".into();
        let replacement = clients.recv_timeout(WAIT).unwrap();
        assert!(!replacement.same_connection(&original));
        assert!(
            store
                .protect_catalog(state, Instant::now(), true)
                .contains(&id)
        );
        store.poll_saves(state).unwrap();
        let Command::SaveTaskState { sessions, .. } = peer.next().command else {
            panic!()
        };
        assert_eq!(sessions[0].title, "edited offline");
        peer.ack();
        store.poll_saves(state).unwrap();
        assert!(state.dirty_sessions.versions.is_empty());
    });
}

fn draft(text: &str) -> ComposerDraft {
    ComposerDraft {
        text: text.to_owned(),
        ..Default::default()
    }
}

fn draft_changes(peer: &Peer) -> Vec<ComposerDraftChange> {
    let Command::ApplyComposerDraftChanges { changes } = peer.next().command else {
        panic!("expected draft changes")
    };
    changes
}

fn reply_to_draft(peer: &Peer) {
    peer.replies
        .send(Some(ResponseOutcome::Ok {
            payload: ResponsePayload::Ack,
        }))
        .unwrap();
}

#[test]
fn draft_saves_coalesce_without_replaying_a_reverted_rejected_write() {
    with_peer(true, |store, peer, _| {
        let writer = ComposerDraftStore::remote(store.daemon.clone());
        let key = ComposerDraftKey::Session(Uuid::new_v4());
        let other = ComposerDraftKey::NewSession(Uuid::new_v4());
        let mut drafts = ComposerDrafts::default();
        drafts.set(other, draft("untouched"));
        assert!(writer.adopt_initial_drafts(&drafts));
        drafts.set(key, draft("submitted"));
        let first = {
            let writer = writer.clone();
            let drafts = drafts.clone();
            std::thread::spawn(move || writer.save(drafts, 1))
        };
        assert_eq!(
            draft_changes(peer),
            vec![ComposerDraftChange {
                target: key.into(),
                draft: Some(draft("submitted")),
            }]
        );
        for generation in 2..=40 {
            drafts.set(key, draft(&format!("edit {generation}")));
            writer.save(drafts.clone(), generation).unwrap();
        }
        drafts.remove(key);
        writer.save(drafts.clone(), 41).unwrap();
        writer.save(ComposerDrafts::default(), 10).unwrap();
        assert!(!writer.saved_through(1));
        assert!(!writer.adopt_initial_drafts(&ComposerDrafts::default()));
        peer.replies
            .send(Some(ResponseOutcome::Error {
                error: RpcError {
                    message: "write refused".into(),
                },
            }))
            .unwrap();
        first.join().unwrap().unwrap();
        assert!(writer.saved_through(41));
        assert!(peer.requests.is_empty());

        // Another client could have created this key after our rejection.
        // Editing a different key must not send a stale delete.
        drafts.set(other, draft("edited"));
        reply_to_draft(peer);
        writer.save(drafts, 42).unwrap();
        assert_eq!(
            draft_changes(peer),
            vec![ComposerDraftChange {
                target: other.into(),
                draft: Some(draft("edited")),
            }]
        );
    });
}

fn guarded_draft_changes(peer: &Peer) -> Vec<ConditionalDraftChange> {
    let Command::CompareComposerDraftChanges { changes } = peer.next().command else {
        panic!("expected guarded draft changes")
    };
    changes
}

#[test]
fn desktop_writer_projects_pending_uploads_before_comparing_and_saving() {
    use launcher_protocol::attachments::{PathSource, PathTag};
    with_capabilities(true, true, |store, peer, _| {
        let writer = ComposerDraftStore::remote(store.daemon.clone());
        let key = ComposerDraftKey::Session(Uuid::new_v4());
        let mut drafts = ComposerDrafts::default();
        let mut editing = draft("🙂\u{fffc}");
        editing
            .attachments
            .push(launcher_protocol::persistence::ComposerDraftAttachment {
                path: Default::default(),
                mention: String::new(),
                name: String::new(),
                is_dir: false,
                is_image: false,
                blob_reference: None,
                tag: Some(PathTag {
                    id: "transfer".into(),
                    start: 2,
                    end: 3,
                    source: PathSource::Pending,
                }),
            });
        drafts.set(key, editing);
        reply_to_draft(peer);
        writer.save(drafts.clone(), 1).unwrap();
        let first = guarded_draft_changes(peer).pop().unwrap();
        assert_eq!(first.change.draft, Some(draft("🙂")));
        writer.save(drafts.clone(), 2).unwrap();
        assert!(peer.requests.is_empty());
        drafts.set(key, draft("🙂 updated"));
        reply_to_draft(peer);
        writer.save(drafts, 3).unwrap();
        let next = guarded_draft_changes(peer).pop().unwrap();
        assert_eq!(
            next.expected,
            Some(launcher_protocol::persistence::ExpectedDraft::Version(
                draft("🙂").version().unwrap()
            ))
        );
    });
}

#[test]
fn draft_revert_after_lost_ack_reuses_only_that_attempts_id() {
    with_capabilities(true, true, |store, peer, _| {
        let writer = ComposerDraftStore::remote(store.daemon.clone());
        let clients = store.daemon.subscribe_clients();
        let original = clients.recv_timeout(WAIT).unwrap();
        let key = ComposerDraftKey::Session(Uuid::new_v4());
        let mut drafts = ComposerDrafts::default();
        drafts.set(key, draft("sent"));
        let first = {
            let writer = writer.clone();
            std::thread::spawn(move || writer.save(drafts, 1))
        };
        let sent = guarded_draft_changes(peer).pop().unwrap();
        assert_eq!(sent.expected, None);
        peer.replies.send(None).unwrap();
        assert!(first.join().unwrap().is_err());
        assert!(!writer.saved_through(1));
        assert!(
            !clients
                .recv_timeout(WAIT)
                .unwrap()
                .same_connection(&original)
        );
        reply_to_draft(peer);
        writer.save(ComposerDrafts::default(), 2).unwrap();
        let revert = guarded_draft_changes(peer).pop().unwrap();
        assert_eq!(revert.write_id, sent.write_id);
        assert_eq!(revert.change.target, key.into());
        assert_eq!(revert.expected, None);
        assert_eq!(revert.change.draft, None);
        assert!(writer.saved_through(2));
    });
}

#[test]
fn legacy_reconnect_only_undoes_a_missing_ack_over_the_observed_attempt() {
    with_peer(true, |store, peer, _| {
        let writer = ComposerDraftStore::remote(store.daemon.clone());
        let clients = store.daemon.subscribe_clients();
        let original = clients.recv_timeout(WAIT).unwrap();
        let key = ComposerDraftKey::Session(Uuid::new_v4());
        let mut drafts = ComposerDrafts::default();
        drafts.set(key, draft("sent"));
        let first = {
            let writer = writer.clone();
            std::thread::spawn(move || writer.save(drafts, 1))
        };
        assert_eq!(draft_changes(peer).len(), 1);
        peer.replies.send(None).unwrap();
        assert!(first.join().unwrap().is_err());
        assert!(
            !clients
                .recv_timeout(WAIT)
                .unwrap()
                .same_connection(&original)
        );

        let revert = |generation, text| {
            let writer = writer.clone();
            let attempt =
                std::thread::spawn(move || writer.save(ComposerDrafts::default(), generation));
            assert!(matches!(peer.next().command, Command::LoadComposerDrafts));
            let mut drafts = ComposerDrafts::default();
            drafts.set(key, draft(text));
            peer.replies
                .send(Some(ResponseOutcome::Ok {
                    payload: ResponsePayload::ComposerDrafts { drafts },
                }))
                .unwrap();
            attempt
        };
        assert!(revert(2, "another author").join().unwrap().is_err());
        assert!(peer.requests.is_empty());
        assert!(!writer.saved_through(2));
        let retry = revert(3, "sent");
        assert_eq!(draft_changes(peer)[0].draft, None);
        reply_to_draft(peer);
        retry.join().unwrap().unwrap();
        assert!(writer.saved_through(3));
    });
}

#[test]
fn draft_conflict_keeps_one_recovery_id_and_does_not_replay_unrelated_edits() {
    with_capabilities(true, true, |store, peer, _| {
        let writer = ComposerDraftStore::remote(store.daemon.clone());
        let key = ComposerDraftKey::Session(Uuid::new_v4());
        let other = ComposerDraftKey::NewSession(Uuid::new_v4());
        let mut drafts = ComposerDrafts::default();
        drafts.set(key, draft("baseline"));
        assert!(writer.adopt_initial_drafts(&drafts));
        drafts.set(key, draft("first"));
        drafts.set(other, draft("other"));
        let conflict = || {
            peer.replies
                .send(Some(ResponseOutcome::Ok {
                    payload: ResponsePayload::DraftConflicts {
                        targets: vec![key.into()],
                    },
                }))
                .unwrap();
        };
        conflict();
        assert!(writer.save(drafts.clone(), 1).is_err());
        let changes = guarded_draft_changes(peer);
        assert_eq!(changes.len(), 2);
        let first = changes
            .iter()
            .find(|edit| edit.change.target == key.into())
            .unwrap();
        assert_eq!(
            first.expected,
            Some(ExpectedDraft::Version(draft("baseline").version().unwrap()))
        );

        drafts.set(other, draft("edited elsewhere"));
        reply_to_draft(peer);
        writer.save(drafts.clone(), 2).unwrap();
        let edits = guarded_draft_changes(peer);
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].change.target, other.into());
        assert_eq!(
            edits[0].expected,
            Some(ExpectedDraft::Version(draft("other").version().unwrap()))
        );

        drafts.set(key, draft("second"));
        conflict();
        writer.save(drafts, 3).unwrap();
        let edits = guarded_draft_changes(peer);
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].write_id, first.write_id);
    });
}

#[test]
fn draft_quit_keeps_edits_in_memory_while_an_older_request_is_stalled() {
    with_peer(true, |store, peer, _| {
        let writer = ComposerDraftStore::remote(store.daemon.clone());
        let directory = peer.directory.join("draft-recovery");
        let key = ComposerDraftKey::NewSession(Uuid::new_v4());
        let unrelated = ComposerDraftKey::Session(Uuid::new_v4());
        let submitted = ComposerDraftKey::Session(Uuid::new_v4());
        let mut drafts = ComposerDrafts::default();
        drafts.set(unrelated, draft("other client"));
        drafts.set(submitted, draft("sent"));
        assert!(writer.adopt_initial_drafts(&drafts));
        drafts.set(key, draft("old"));
        let first = {
            let writer = writer.clone();
            let drafts = drafts.clone();
            std::thread::spawn(move || writer.save(drafts, 1))
        };
        let _ = draft_changes(peer);
        drafts.set(key, draft("inside debounce window"));
        drafts.remove(submitted);
        let result = smol::block_on(writer.flush_on_quit(drafts, 2));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(!writer.saved_through(2));
        assert!(!directory.exists());
        reply_to_draft(peer);
        assert_eq!(draft_changes(peer).len(), 2);
        assert!(!writer.saved_through(2));
        reply_to_draft(peer);
        first.join().unwrap().unwrap();
        assert!(writer.saved_through(2));
        assert!(!directory.exists());
    });
}

#[test]
fn first_draft_save_timeout_leaves_no_device_copy_before_ack() {
    with_peer(true, |store, peer, _| {
        let writer = ComposerDraftStore::remote(store.daemon.clone());
        let directory = peer.directory.join("draft-recovery");
        let mut drafts = ComposerDrafts::default();
        drafts.set(
            ComposerDraftKey::Session(Uuid::new_v4()),
            draft("last edit"),
        );
        let result = smol::block_on(writer.flush_on_quit(drafts.clone(), 1));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(!writer.saved_through(1));
        assert!(!directory.exists());
        // A late ACK must still reach the writer after the quit future returns.
        assert_eq!(draft_changes(peer).len(), 1);
        reply_to_draft(peer);
        let deadline = Instant::now() + WAIT;
        while !writer.saved_through(1) {
            assert!(Instant::now() < deadline, "late ACK was lost");
            std::thread::sleep(Duration::from_millis(5));
        }
    });
}

#[test]
fn acknowledged_draft_quit_and_deletion_only_failures_leave_no_recovery_files() {
    with_peer(true, |store, peer, _| {
        let writer = ComposerDraftStore::remote(store.daemon.clone());
        let directory = peer.directory.join("draft-recovery");
        let key = ComposerDraftKey::Session(Uuid::new_v4());
        let mut drafts = ComposerDrafts::default();
        drafts.set(key, draft("saved"));
        reply_to_draft(peer);
        smol::block_on(writer.flush_on_quit(drafts, 1)).unwrap();
        let _ = draft_changes(peer);
        assert!(writer.saved_through(1));
        assert!(!directory.exists() || fs::read_dir(&directory).unwrap().next().is_none());
        peer.replies
            .send(Some(ResponseOutcome::Error {
                error: RpcError {
                    message: "offline".into(),
                },
            }))
            .unwrap();
        assert!(smol::block_on(writer.flush_on_quit(ComposerDrafts::default(), 2)).is_err());
        assert_eq!(draft_changes(peer)[0].draft, None);
        assert!(!directory.exists() || fs::read_dir(&directory).unwrap().next().is_none());
    });
}

#[test]
fn dropping_the_quit_waiter_does_not_cancel_draft_submission() {
    with_peer(true, |store, peer, _| {
        let writer = ComposerDraftStore::remote(store.daemon.clone());
        let directory = peer.directory.join("draft-recovery");
        let key = ComposerDraftKey::NewSession(Uuid::new_v4());
        let mut drafts = ComposerDrafts::default();
        drafts.set(key, draft("inside debounce"));

        // GPUI can run out of time before it polls all of its quit futures.
        drop(writer.flush_on_quit(drafts.clone(), 1));
        assert_eq!(draft_changes(peer)[0].draft.as_ref(), drafts.get(key));
        assert!(!directory.exists());
        reply_to_draft(peer);
        let deadline = Instant::now() + WAIT;
        while !writer.saved_through(1) {
            assert!(Instant::now() < deadline, "late ACK left an obsolete copy");
            std::thread::sleep(Duration::from_millis(5));
        }
    });
}
