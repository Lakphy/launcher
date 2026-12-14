//! A scripted v9 peer controls exactly when the desktop sees each reply.
use super::*;
use crate::{ClientMessage, Request, ResponseOutcome, RpcError, ServerMessage};
use crossbeam_channel::{Receiver, Sender, bounded};
use std::net::TcpListener;

const WAIT: Duration = Duration::from_secs(5);

struct Peer {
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
        smol::block_on(smol::future::race(
            async { self.wake.recv().await.unwrap() },
            async {
                smol::Timer::after(WAIT).await;
                panic!("no writer wake")
            },
        ));
    }

    fn ack(&self) {
        self.answer(ResponseOutcome::Ok {
            payload: ResponsePayload::Ack,
        });
    }
}

fn with_peer(compact: bool, test: impl FnOnce(&mut StateStore, &Peer, &mut PersistedState)) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let (tx, requests) = bounded(1);
    let (replies, rx) = bounded(1);
    let (wake_tx, wake) = smol::channel::bounded(1);
    let server = std::thread::spawn(move || {
        'connections: loop {
            let (tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(WAIT)).unwrap();
            let mut socket = tungstenite::accept(tcp).unwrap();
            let hello = socket.read().unwrap();
            assert!(matches!(
                serde_json::from_str::<ClientMessage>(hello.to_text().unwrap()).unwrap(),
                ClientMessage::Hello { .. }
            ));
            let capabilities = if compact {
                vec!["compactTaskAck"]
            } else {
                Vec::new()
            };
            let hello = serde_json::json!({
                "type": "hello", "protocolVersion": 9, "daemonVersion": "test",
                "capabilities": capabilities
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
        store.app_settings_path = temp.join("app.json");
        store.app_state_path = temp.join("state.json");
        store.path = temp.join("app.db");
        store.legacy_settings_paths.clear();
        store.set_save_wake(wake_tx);
        let mut state = PersistedState::fresh(temp.clone());
        let id = state.sessions[0].id;
        state.session_mut(id).unwrap().begin_turn("question");
        let peer = Peer {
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
        assert!(store.app_state_path.is_file());
        peer.ack();
        let Command::SaveTaskState { sessions, .. } = peer.next().command else {
            panic!()
        };
        assert_eq!(sessions[0].title, "final");
        peer.ack();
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
