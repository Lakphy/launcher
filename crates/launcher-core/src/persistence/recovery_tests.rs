//! Each case owns a fresh directory, including settings and attachment paths.
use super::*;
use crate::model::{ReportedCommand, RuntimeEventCursor, ThreadGoal, ThreadGoalStatus, TurnStatus};
use crate::{
    Command, DaemonSettingsStore, ResponsePayload, ServerOptions, daemon::LauncherBackend,
};
use launcher_client::DaemonClient;
use std::sync::atomic::{AtomicBool, Ordering};

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("launcher-recovery-{}", Uuid::new_v4()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn store(&self) -> StateStore {
        StateStore::daemon(self.0.join("app.db"))
    }

    fn state(&self) -> PersistedState {
        let mut state = PersistedState::fresh(self.0.clone());
        let session = &mut state.sessions[0];
        session.begin_turn("question");
        session.mark_active_turn_provider_started();
        session.push_message(MessageRole::Assistant, "answer");
        session.finish_active_turn(TurnStatus::Completed);
        session.runtime_event_cursor = Some(RuntimeEventCursor {
            runtime_id: Uuid::new_v4(),
            epoch: Uuid::new_v4(),
            sequence: 5,
        });
        state
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn managed_worker_cannot_bootstrap_a_missing_empty_or_foreign_database() {
    let tmp = Scratch::new();
    let path = tmp.0.join("data/app.db");
    let worker = || StateStore::managed_existing(path.clone());
    assert!(worker().load().is_err());
    assert!(!path.parent().unwrap().exists());
    fs::create_dir(path.parent().unwrap()).unwrap();
    assert!(worker().load().is_err());
    worker().blob_sweep()();
    assert!(!path.exists());
    fs::write(&path, []).unwrap();
    assert!(worker().load().is_err());
    assert_eq!(fs::metadata(&path).unwrap().len(), 0);
    let foreign = Connection::open(&path).unwrap();
    foreign
        .execute_batch("CREATE TABLE unrelated (id INTEGER PRIMARY KEY)")
        .unwrap();
    assert!(worker().load().is_err());
    assert_eq!(
        foreign
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE name = 'migrations'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
    drop(foreign);
    fs::remove_file(&path).unwrap();

    let mut state = tmp.state();
    StateStore::managed(path.clone()).save(&mut state).unwrap();
    let store = worker();
    assert_eq!(store.load().unwrap().sessions[0].id, state.sessions[0].id);
    assert_eq!(
        worker().load().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}

#[cfg(unix)]
#[test]
fn managed_worker_rejects_symlinked_database_and_writer_lock() {
    let tmp = Scratch::new();
    let path = tmp.0.join("app.db");
    tmp.store().load().unwrap();
    let alias = tmp.0.join("alias.db");
    std::os::unix::fs::symlink(&path, &alias).unwrap();
    assert!(StateStore::managed_existing(alias).load().is_err());
    let lock = path.with_added_extension("writer.lock");
    fs::remove_file(&lock).unwrap();
    std::os::unix::fs::symlink(&path, &lock).unwrap();
    assert!(StateStore::managed_existing(path.clone()).load().is_err());
    fs::remove_file(lock).unwrap();
    StateStore::managed_existing(path).load().unwrap();
}

#[test]
#[cfg(unix)]
fn inherited_descriptor_does_not_extend_or_release_the_next_writer_lease() {
    let tmp = Scratch::new();
    let owner = tmp.store();
    owner.load().unwrap();
    // dup shares the exact open file description a concurrent fork inherits.
    // Hold it across teardown deterministically, without forking the harness.
    let inherited = owner
        .writer
        .lock()
        .as_ref()
        .unwrap()
        .file
        .try_clone()
        .unwrap();
    let successor = tmp.store();
    assert_eq!(
        successor.load().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    drop(owner);
    successor.load().unwrap();
    drop(inherited);
    assert_eq!(
        tmp.store().load().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}

#[test]
fn managed_writer_excludes_second_daemon_until_drop() {
    let tmp = Scratch::new();
    let writer = StateStore::managed(tmp.0.join("app.db"));
    writer.load().unwrap();
    writer.load().unwrap();
    let sync: i64 = writer
        .storage
        .lock()
        .as_ref()
        .unwrap()
        .connection
        .query_row("PRAGMA synchronous", [], |row| row.get(0))
        .unwrap();
    assert_eq!(sync, 2);
    let second = tmp.store();
    assert_eq!(second.load().unwrap_err().kind(), io::ErrorKind::WouldBlock);
    drop(writer);
    second.load().unwrap();
}

#[test]
fn damaged_catalog_is_not_published_as_a_partial_snapshot() {
    let tmp = Scratch::new();
    let mut state = tmp.state();
    tmp.store().save(&mut state).unwrap();
    let connection = Connection::open(tmp.0.join("app.db")).unwrap();
    for (damage, restore) in [
        (
            "UPDATE projects SET name = x'FF'",
            "UPDATE projects SET name = 'restored'",
        ),
        (
            "UPDATE sessions SET status = 'unknown'",
            "UPDATE sessions SET status = 'idle'",
        ),
    ] {
        connection.execute(damage, []).unwrap();
        let store = tmp.store();
        assert!(store.load().is_err());
        assert!(store.storage.lock().is_none());
        connection.execute(restore, []).unwrap();
        assert_eq!(store.load().unwrap().sessions.len(), 1);
    }
}

#[test]
fn wal_snapshot_restores_in_isolation_without_overwriting_later_commits() {
    let live = Scratch::new();
    let restore = Scratch::new();
    let mut state = live.state();
    let id = state.sessions[0].id;
    let before = serde_json::to_value(&state.sessions[0]).unwrap();
    let store = StateStore::managed(live.0.join("app.db"));
    store.save(&mut state).unwrap();
    // Exercise a SQLite-level consistent snapshot while the writer remains
    // open. A filesystem copy of app.db alone can miss committed WAL frames.
    let source = Connection::open(live.0.join("app.db")).unwrap();
    source
        .execute(
            "VACUUM INTO ?1",
            [restore.0.join("app.db").to_string_lossy()],
        )
        .unwrap();
    drop(source);
    state
        .session_mut(id)
        .unwrap()
        .push_message(MessageRole::System, "new commit");
    store.save(&mut state).unwrap();
    let after = serde_json::to_value(&state.sessions[0]).unwrap();
    assert_ne!(before, after);
    drop(store);

    for (directory, expected) in [(&restore, before), (&live, after)] {
        let store = directory.store();
        let mut state = store.load().unwrap();
        assert_eq!(state.sessions.len(), 1);
        store.hydrate(&mut state.sessions[0]).unwrap();
        assert_eq!(serde_json::to_value(&state.sessions[0]).unwrap(), expected);
    }
}

#[test]
fn full_detail_survives_cold_hydration_skeleton_rename_and_eviction() {
    let tmp = Scratch::new();
    let mut state = tmp.state();
    let session = &mut state.sessions[0];
    session.agent_preset = Some("research".into());
    session.available_commands.push(ReportedCommand {
        name: "compact".into(),
        description: "Summarize".into(),
    });
    session.thread_goal = Some(ThreadGoal {
        objective: "round trip".into(),
        status: ThreadGoalStatus::Paused,
        token_budget: Some(3000),
        tokens_used: 123,
        time_used_seconds: 2,
    });
    let mut expected = session.clone();
    expected.title = "renamed while cold".into();
    tmp.store().save(&mut state).unwrap();
    let store = tmp.store();
    let mut cold = store.load().unwrap();
    cold.session_mut(expected.id)
        .unwrap()
        .title
        .clone_from(&expected.title);
    store.save(&mut cold).unwrap();
    for _ in 0..2 {
        store.hydrate(&mut cold.sessions[0]).unwrap();
        assert_eq!(
            serde_json::to_value(&cold.sessions[0]).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
        assert_eq!(cold.trim_idle_transcripts(&HashSet::new(), 0), 1);
    }
}

#[test]
fn replace_reorder_and_truncate_match_snapshot_on_warm_and_cold_connections() {
    for cold in [false, true] {
        let tmp = Scratch::new();
        let mut store = tmp.store();
        let mut state = tmp.state();
        let id = state.sessions[0].id;
        state.sessions[0].push_message(MessageRole::System, "middle");
        state.sessions[0].push_message(MessageRole::System, "obsolete");
        store.save(&mut state).unwrap();
        if cold {
            drop(store);
            store = tmp.store();
            store.load().unwrap();
        }
        let messages = &mut state.session_mut(id).unwrap().messages;
        messages[1].id = Uuid::new_v4();
        messages.swap(1, 2);
        messages.pop();
        let expected = serde_json::to_value(messages).unwrap();
        store.save(&mut state).unwrap();
        drop(store);

        let reopened = tmp.store();
        let mut restored = reopened.load().unwrap();
        reopened.hydrate(&mut restored.sessions[0]).unwrap();
        assert_eq!(
            serde_json::to_value(&restored.sessions[0].messages).unwrap(),
            expected
        );
    }
}

#[test]
fn cross_session_and_duplicate_message_ids_are_rejected_without_overwrite() {
    let tmp = Scratch::new();
    let store = tmp.store();
    let mut state = tmp.state();
    store.save(&mut state).unwrap();
    let original = state.sessions[0].clone();
    let mut other = original.clone();
    other.id = Uuid::new_v4();
    let mut duplicate = original.clone();
    duplicate.messages[1].id = duplicate.messages[0].id;
    for bad in [other, duplicate] {
        let projects = state.projects.clone();
        let result = store.update_sessions(&mut state, projects, vec![bad], None);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert_eq!(state.sessions.len(), 1);
        assert!(state.dirty_sessions.is_empty());
        assert_eq!(
            serde_json::to_value(&state.sessions[0]).unwrap(),
            serde_json::to_value(&original).unwrap()
        );
    }
}

#[test]
fn rejected_commit_restores_catalog_fingerprints_and_dirty_set_then_retries() {
    let tmp = Scratch::new();
    let store = tmp.store();
    let mut state = tmp.state();
    let deleted = state.sessions[0].id;
    let old = state.projects[0].name.clone();
    let mut edit = AgentSession::new(state.projects[0].id, ProviderKind::Codex);
    edit.begin_turn("old prompt");
    state.push_session(edit.clone());
    store.save(&mut state).unwrap();
    state.mark_session_dirty(deleted);

    // This trigger succeeds. Only COMMIT checks the deferred foreign key.
    let execute = |sql: &str| {
        store
            .storage
            .lock()
            .as_ref()
            .unwrap()
            .connection
            .execute_batch(sql)
            .unwrap();
    };
    execute(
        "PRAGMA foreign_keys = ON;
        CREATE TABLE missing (id INTEGER PRIMARY KEY);
        CREATE TABLE commit_fault (v INTEGER REFERENCES missing(id) DEFERRABLE INITIALLY DEFERRED);
        CREATE TRIGGER fail_commit AFTER DELETE ON sessions
        BEGIN INSERT INTO commit_fault VALUES (1); END;",
    );
    let mut projects = state.projects.clone();
    projects[0].name = "after retry".into();
    edit.messages[0].content = "new prompt".into();
    let mut inserted = AgentSession::new(projects[0].id, ProviderKind::Codex);
    inserted.begin_turn("new session");
    let updates = vec![edit.clone(), inserted.clone()];
    let failed =
        store.update_sessions(&mut state, projects.clone(), updates.clone(), Some(deleted));
    assert!(failed.unwrap_err().to_string().contains("FOREIGN KEY"));
    assert_eq!(state.projects[0].name, old);
    assert_eq!(state.sessions.len(), 2);
    assert_eq!(state.sessions[0].id, deleted);
    assert_eq!(state.sessions[1].messages[0].content, "old prompt");
    assert_eq!(state.dirty_sessions, HashSet::from([deleted]));
    assert!(store.removed_session_ids().unwrap().is_empty());
    {
        let guard = store.storage.lock();
        let cache = guard.as_ref().unwrap();
        assert_eq!(cache.persisted_sessions, HashSet::from([deleted, edit.id]));
        assert!(cache.written_messages.contains_key(&deleted));
        assert!(!cache.written_messages.contains_key(&inserted.id));
    }
    execute("DROP TRIGGER fail_commit");
    store
        .update_sessions(&mut state, projects, updates, Some(deleted))
        .unwrap();
    drop(store);
    let reopened = tmp.store();
    let mut restored = reopened.load().unwrap();
    assert_eq!(
        reopened.removed_session_ids().unwrap(),
        HashSet::from([deleted])
    );
    assert_eq!(restored.projects[0].name, "after retry");
    assert_eq!(restored.sessions.len(), 2);
    assert!(restored.sessions.iter().all(|s| s.id != deleted));
    let saved = restored
        .sessions
        .iter_mut()
        .find(|s| s.id == edit.id)
        .unwrap();
    reopened.hydrate(saved).unwrap();
    assert_eq!(saved.messages[0].content, "new prompt");
}

#[test]
fn migration_preserves_each_conflicting_row_and_pins_its_assets() {
    let tmp = Scratch::new();
    let db = tmp.0.join("app.db");
    let connection = Connection::open(&db).unwrap();
    connection.execute_batch(MIGRATIONS_TABLE).unwrap();
    for (tag, sql) in &MIGRATIONS[..3] {
        connection.execute_batch(sql).unwrap();
        connection
            .execute("INSERT INTO migrations VALUES(?1, 0)", params![tag])
            .unwrap();
    }
    let state = tmp.state();
    let session = &state.sessions[0];
    let id = session.id.to_string();
    connection
        .execute(
            UPSERT_SESSION,
            rusqlite::params_from_iter(session_params(session)),
        )
        .unwrap();
    let blob = format!("{}123456.png", crate::blob_store::BLOB_SCHEME);
    let detail = format!(r#"{{ "snapshot": "{blob}" }}"#);
    let attachment = format!("{}asset", crate::attachments::ATTACHMENT_SCHEME);
    let raw = format!(r#"[ {{ "blob_reference": "{attachment}" }} ]"#);
    connection
        .execute(UPSERT_SESSION_DETAIL, params![id, detail])
        .unwrap();
    for (pos, body) in [(0, "question"), (1, "partial"), (1, "complete")] {
        connection
            .execute(
                UPSERT_MESSAGE,
                params![
                    Uuid::new_v4().to_string(),
                    id,
                    None::<String>,
                    pos,
                    "assistant",
                    body,
                    "display",
                    raw,
                    12,
                    0
                ],
            )
            .unwrap();
    }
    apply_migrations(&connection).unwrap();
    assert_eq!(apply_migrations(&connection).unwrap(), 0);
    // An audit can be exported before any repair, with both conflicting
    // candidates and the rest of the transcript still present.
    let store = tmp.store();
    let mut archive = Vec::new();
    assert_eq!(store.export_session_conflicts(&mut archive).unwrap(), 1);
    let audit: serde_json::Value = serde_json::from_slice(&archive).unwrap();
    assert_eq!(audit["session"]["id"], id);
    assert_eq!(audit["detail"], detail);
    assert_eq!(audit["messages"].as_array().unwrap().len(), 3);
    assert_eq!(audit["messages"][1]["content"], "partial");
    assert_eq!(audit["messages"][2]["content"], "complete");
    assert_eq!(audit["messages"][2]["attachments"], raw);
    assert_eq!(audit["messages"][2]["display_content"], "display");
    assert_ne!(audit["messages"][1]["id"], audit["messages"][2]["id"]);
    assert_eq!(
        connection
            .query_row("SELECT COUNT(*) FROM messages", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        3
    );
    // Simulate a later reviewed replacement. Its original attachments and
    // detail must remain recoverable even with no live session references.
    connection
        .execute_batch("DELETE FROM messages; DELETE FROM session_details;")
        .unwrap();
    assert!(
        live_attachment_references(&connection)
            .unwrap()
            .contains(&attachment)
    );
    assert!(live_blob_references(&connection).unwrap().contains(&blob));
    let mut reexported = Vec::new();
    store.export_session_conflicts(&mut reexported).unwrap();
    assert_eq!(archive, reexported);
}

/// Run through real, authenticated client sockets. Wait for all connection
/// workers to drop the database lease before reopening the same directory.
fn with_clients(tmp: &Scratch, test: impl FnOnce(DaemonClient, DaemonClient)) {
    with_daemon(tmp, |address, token| {
        test(
            DaemonClient::connect(address, token.clone()).unwrap(),
            DaemonClient::connect(address, token).unwrap(),
        )
    });
}

fn with_daemon(tmp: &Scratch, test: impl FnOnce(&str, String)) {
    let backend = Arc::new(
        LauncherBackend::new(
            DaemonSettingsStore::open(tmp.0.join("settings.json")).unwrap(),
            tmp.store(),
        )
        .unwrap(),
    );
    // Hold the final Arc here. A Weak count reaching zero would only tell
    // us that destruction has begun, not that SQLite and the lease closed.
    let serving_backend = Arc::clone(&backend);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let token = Uuid::new_v4().to_string();
    let secret = token.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let done = stop.clone();
    let server = std::thread::spawn(move || {
        crate::serve(
            listener,
            secret,
            serving_backend,
            done,
            ServerOptions::default(),
        )
        .unwrap()
    });
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        test(&address, token);
    }));
    stop.store(true, Ordering::Release);
    server.join().unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while Arc::strong_count(&backend) > 1 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let Ok(backend) = Arc::try_unwrap(backend) else {
        panic!("server workers still own the task database after shutdown");
    };
    drop(backend);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[test]
fn store_identity_survives_worker_restart_and_rejects_another_database_before_resume() {
    use serde_json::json;

    let original = Scratch::new();
    let mut identity = None;
    with_daemon(&original, |address, token| {
        let info = DaemonClient::probe(address, &token, Duration::from_secs(5)).unwrap();
        assert_eq!(info.instance_id, None);
        identity = Some((info.store_id.unwrap(), info.epoch.unwrap()));
    });
    let (store_id, epoch) = identity.unwrap();
    with_daemon(&original, |address, token| {
        let client =
            DaemonClient::connect_with_pins(address, token, vec![], None, Some(store_id)).unwrap();
        assert_eq!(client.daemon_info().store_id, Some(store_id));
        assert_ne!(client.daemon_info().epoch, Some(epoch));
    });
    with_daemon(&Scratch::new(), |address, token| {
        let info = DaemonClient::probe(address, &token, Duration::from_secs(5)).unwrap();
        assert_ne!(info.store_id.unwrap(), store_id);
        // Use a raw socket so a client-side check cannot mask an accepting server.
        let tcp = std::net::TcpStream::connect(address).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (mut ws, _) = tungstenite::client(format!("ws://{address}/v1"), tcp).unwrap();
        ws.send(tungstenite::Message::text(
            json!({
                "type":"hello", "protocolVersion":9, "clientId":Uuid::new_v4(),
                "token":token, "expectedStoreId":store_id, "resumePages":1
            })
            .to_string(),
        ))
        .unwrap();
        let reply: serde_json::Value =
            serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(
            reply,
            json!({"type":"rejected", "message":"instance mismatch"})
        );
    });
}

#[test]
fn rejected_draft_followed_by_revert_cannot_erase_another_clients_accepted_draft() {
    use launcher_client::{DaemonSupervisor, persistence::ComposerDraftStore as Writer};
    let tmp = Scratch::new();
    let key = ComposerDraftKey::Session(Uuid::new_v4());
    let other = ComposerDraftKey::NewSession(Uuid::new_v4());
    let draft = |text: &str| ComposerDraft {
        text: text.to_owned(),
        ..Default::default()
    };
    with_daemon(&tmp, |address, token| {
        let first = Writer::remote(DaemonSupervisor::connect(address, token.clone()).unwrap());
        let second = Writer::remote(DaemonSupervisor::connect(address, token).unwrap());
        let mut a = first.load().unwrap();
        let mut b = second.load().unwrap();
        // Block the write even when the test runs as an administrative user.
        let path = tmp.0.join(COMPOSER_DRAFTS_FILENAME);
        fs::create_dir(&path).unwrap();
        a.set(key, draft("unsent"));
        assert!(first.save(a.clone(), 1).is_err());
        a.remove(key);
        first.save(a.clone(), 2).unwrap();
        assert!(first.saved_through(2));
        fs::remove_dir(path).unwrap();

        b.set(key, draft("second client"));
        second.save(b.clone(), 1).unwrap();
        a.set(other, draft("unrelated"));
        first.save(a.clone(), 3).unwrap();
        b.set(other, draft("unrelated"));
        assert_eq!(second.load().unwrap(), b);

        // Even an explicit subsequent edit to that stale key cannot replace
        // the second author's text. The independent key still commits.
        a.set(key, draft("first client"));
        a.set(other, draft("latest"));
        assert!(first.save(a, 4).is_err());
        b.set(other, draft("latest"));
        assert_eq!(second.load().unwrap(), b);
    });
}

#[test]
fn two_clients_replace_assistant_at_same_sequence_and_old_snapshot_cannot_undelete_after_restart() {
    let tmp = Scratch::new();
    let state = tmp.state();
    let original = state.sessions[0].clone();
    let session_id = original.id;
    let mut replacement = original.clone();
    let new_id = Uuid::new_v4();
    replacement.messages[1].id = new_id;
    let save = |client: &DaemonClient, snapshot: &AgentSession| {
        let response = client
            .request(
                Uuid::nil(),
                Uuid::nil(),
                Command::SaveTaskState {
                    compact_ack: None,
                    projects: state.projects.clone(),
                    live_session_ids: vec![session_id],
                    sessions: vec![snapshot.clone()],
                },
            )
            .unwrap();
        let ResponsePayload::TaskStateSaved { sessions } = response else {
            panic!("save failed")
        };
        sessions
    };
    let read = |client: &DaemonClient| {
        let ResponsePayload::Session { session } = client
            .request(
                Uuid::nil(),
                Uuid::nil(),
                Command::HydrateSession { session_id },
            )
            .unwrap()
        else {
            panic!("hydrate failed")
        };
        session
    };
    with_clients(&tmp, |a, b| {
        assert_eq!(save(&a, &original).len(), 1);
        assert_eq!(save(&b, &replacement)[0].messages[1].id, new_id);
        let online = read(&a).unwrap();
        assert_eq!(online.messages.len(), 2);
        assert_eq!(online.messages[1].id, new_id);
    });
    with_clients(&tmp, |a, b| {
        let restored = read(&a).unwrap();
        assert_eq!(restored.messages.len(), 2);
        assert_eq!(restored.messages[1].id, new_id);
        b.request(session_id, Uuid::nil(), Command::RemoveSession)
            .unwrap();
        assert!(read(&a).is_none());
    });
    with_clients(&tmp, |a, b| {
        assert!(save(&a, &original).is_empty());
        assert!(read(&b).is_none());
    });
}

#[test]
fn crashed_submission_is_interrupted_and_requires_explicit_review_without_redelivery() {
    let tmp = Scratch::new();
    let mut state = tmp.state();
    let mut session = state.sessions[0].clone();
    let id = session.id;
    let turn = session.begin_turn("do not repeat");
    let op = journal::Operation::new(
        Uuid::new_v4(),
        id,
        &Command::Prompt {
            context: None,
            prompt: "do not repeat".into(),
            turn_id: Some(turn),
            message_id: Some(session.messages.last().unwrap().id),
        },
    )
    .unwrap();
    {
        let store = tmp.store();
        let projects = state.projects.clone();
        store
            .update_with_change(
                &mut state,
                projects,
                vec![session],
                None,
                Some(&journal::Change {
                    session_id: id,
                    expected: Some(0),
                    payload: "{}",
                    kind: "prompt",
                    operation: Some(&op),
                    terminal: false,
                }),
            )
            .unwrap();
        assert!(matches!(
            store.replay_operation(&op).unwrap(),
            Some(ResponsePayload::Ack)
        ));
        // No terminal event, equivalent to process death after dispatch.
    }
    with_clients(&tmp, |a, b| {
        let ResponsePayload::ReviewOperations { operations } = a
            .request(Uuid::nil(), Uuid::nil(), Command::ReviewOperations)
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(operations.len(), 1);
        assert_eq!(operations[0].phase, "needsReview");
        assert_eq!(operations[0].operation_id, op.id);
        let ResponsePayload::Session {
            session: Some(saved),
        } = b
            .request(id, Uuid::nil(), Command::HydrateSession { session_id: id })
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(saved.turns.last().unwrap().status, TurnStatus::Interrupted);
        assert!(saved.active_turn_id().is_none());
        let ResponsePayload::SessionHead { revision, .. } =
            b.request(id, Uuid::nil(), Command::SessionHead).unwrap()
        else {
            panic!()
        };
        let review = |expected_revision| Command::ResolveOperation {
            operation_id: op.id,
            expected_revision,
        };
        assert!(a.request(id, Uuid::nil(), review(revision - 1)).is_err());
        b.request(id, Uuid::nil(), review(revision)).unwrap();
        assert!(
            matches!(a.request(id,Uuid::nil(),Command::ReviewOperations).unwrap(),ResponsePayload::ReviewOperations{operations} if operations.is_empty())
        );
    });
    let store = tmp.store();
    store.load().unwrap();
    assert!(store.replay_operation(&op).is_err());
    assert_eq!(store.operation_blockers().unwrap(), (0, 0));
}

#[test]
fn failed_external_completion_can_be_reviewed_without_restarting_or_repeating_work() {
    let tmp = Scratch::new();
    let store = tmp.store();
    let mut state = tmp.state();
    store.save(&mut state).unwrap();
    let id = state.sessions[0].id;
    let revision = store.session_head(id).unwrap().revision;
    let start = |turn_count| {
        let op = journal::Operation::new(
            Uuid::new_v4(),
            id,
            &Command::ForkSessionFromResponse {
                turn_count,
                expected_tail_id: None,
            },
        )
        .unwrap();
        store.begin_external(&op).unwrap();
        op
    };
    let failed = start(1);
    let running = start(2);
    let completed = start(3);
    store
        .finish_external(&completed, Some(&ResponsePayload::Ack))
        .unwrap();
    let db = Connection::open(store.path()).unwrap();
    db.execute_batch("CREATE TRIGGER fail_finish BEFORE UPDATE ON operations BEGIN SELECT RAISE(ABORT,'injected completion failure'); END;").unwrap();
    for op in [&failed, &completed] {
        let error = store
            .finish_external(op, Some(&ResponsePayload::Ack))
            .unwrap_err();
        assert!(error.to_string().contains("injected completion failure"));
    }
    assert!(store.replay_operation(&failed).is_err());
    let _ = store.review_operations(id);
    db.execute_batch("DROP TRIGGER fail_finish").unwrap();
    let review = store.review_operations(id).unwrap();
    let phase = |op: &journal::Operation| {
        review
            .iter()
            .find(|r| r.operation_id == op.id)
            .map(|r| r.phase.as_str())
    };
    assert_eq!(phase(&failed), Some("needsReview"));
    assert_eq!(phase(&running), Some("pending"));
    assert_eq!(phase(&completed), None);
    assert!(matches!(
        store.replay_operation(&completed).unwrap(),
        Some(ResponsePayload::Ack)
    ));
    let resolve = |operation_id| {
        let op = journal::Operation::new(
            Uuid::new_v4(),
            id,
            &Command::ResolveOperation {
                operation_id,
                expected_revision: revision,
            },
        )
        .unwrap();
        store.resolve_operation(&op, operation_id, revision)
    };
    assert!(resolve(running.id).is_err());
    resolve(failed.id).unwrap();
    assert!(store.replay_operation(&failed).is_err());
    store
        .finish_external(&running, Some(&ResponsePayload::Ack))
        .unwrap();
    assert_eq!(store.operation_blockers().unwrap(), (0, 0));
}

#[test]
fn failed_event_write_does_not_advance_projection_operation_or_revision() {
    let tmp = Scratch::new();
    let store = tmp.store();
    let mut state = tmp.state();
    store.save(&mut state).unwrap();
    let mut session = state.sessions[0].clone();
    let id = session.id;
    let revision = store.session_head(id).unwrap().revision;
    let old_title = session.title.clone();
    session.title = "rejected".into();
    let op = journal::Operation::new(
        Uuid::new_v4(),
        id,
        &Command::CommitSession {
            expected_revision: revision,
            session: session.clone(),
        },
    )
    .unwrap();
    let db = Connection::open(store.path()).unwrap();
    db.execute_batch("CREATE TRIGGER fail_op BEFORE INSERT ON operations BEGIN SELECT RAISE(ABORT,'injected write error'); END;").unwrap();
    let projects = state.projects.clone();
    assert!(
        store
            .update_with_change(
                &mut state,
                projects,
                vec![session],
                None,
                Some(&journal::Change {
                    session_id: id,
                    expected: Some(revision),
                    payload: "{}",
                    kind: "snapshot",
                    operation: Some(&op),
                    terminal: false
                })
            )
            .is_err()
    );
    assert_eq!(state.sessions[0].title, old_title);
    assert_eq!(store.session_head(id).unwrap().revision, revision);
    assert!(store.replay_operation(&op).unwrap().is_none());
    assert_eq!(
        db.query_row(
            "SELECT title FROM sessions WHERE id=?1",
            [id.to_string()],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        old_title
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM session_events WHERE session_id=?1",
            [id.to_string()],
            |r| r.get::<_, u64>(0)
        )
        .unwrap(),
        revision
    );
}

#[test]
fn event_replay_retention_preserves_tombstone_and_rejects_old_writes() {
    let tmp = Scratch::new();
    let store = tmp.store();
    let mut state = tmp.state();
    store.save(&mut state).unwrap();
    let session = &state.sessions[0];
    let id = session.id;
    let mut db = Connection::open(store.path()).unwrap();
    let transaction = db.transaction().unwrap();
    for _ in 0..280 {
        journal::record(&transaction, id, Some(session), None).unwrap();
    }
    transaction.commit().unwrap();
    let head = store.session_head(id).unwrap();
    assert_eq!(head.sequence - head.earliest + 1, 256);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM session_events WHERE session_id=?1",
            [id.to_string()],
            |r| r.get::<_, usize>(0)
        )
        .unwrap(),
        256
    );
    journal::record(&db, id, None, None).unwrap();
    assert!(journal::record(&db, id, Some(session), None).is_err());
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM session_events WHERE session_id=?1",
            [id.to_string()],
            |r| r.get::<_, usize>(0)
        )
        .unwrap(),
        1
    );
}

#[test]
fn streaming_over_48_mib_keeps_old_message_allocations_and_rolls_back_on_failure() {
    let tmp = Scratch::new();
    let store = tmp.store();
    let mut state = tmp.state();
    let session = &mut state.sessions[0];
    let id = session.id;
    session.messages[0].content = "x".repeat(48 * 1024 * 1024);
    session.begin_turn("next question");
    session.push_message(MessageRole::Assistant, "a");
    store.save(&mut state).unwrap();
    let before = state.sessions[0].messages[0].content.as_ptr();
    let change = journal::Change {
        session_id: id,
        expected: None,
        payload: "{}",
        kind: "provider",
        operation: None,
        terminal: false,
    };
    let start = std::time::Instant::now();
    for _ in 0..10 {
        store
            .apply_runtime(&mut state, 0, &change, &[], &[], |s| {
                s.messages.last_mut().unwrap().content.push('b');
                Ok(())
            })
            .unwrap();
        assert_eq!(before, state.sessions[0].messages[0].content.as_ptr());
    }
    eprintln!(
        "48 MiB history, ten incremental commits: {:?}",
        start.elapsed()
    );
    let db = Connection::open(store.path()).unwrap();
    db.execute_batch("CREATE TRIGGER fail_write BEFORE INSERT ON session_events BEGIN SELECT RAISE(ABORT,'injected write error'); END;").unwrap();
    assert!(
        store
            .apply_runtime(&mut state, 0, &change, &[], &[], |s| {
                s.messages.last_mut().unwrap().content.push('c');
                Ok(())
            })
            .is_err()
    );
    assert!(!state.sessions[0].detail_loaded);
    store.hydrate(&mut state.sessions[0]).unwrap();
    assert_eq!(
        state.sessions[0].messages[0].content.len(),
        48 * 1024 * 1024
    );
    assert_eq!(
        state.sessions[0].messages.last().unwrap().content,
        "abbbbbbbbbb"
    );
}

#[test]
fn first_turn_unwind_keeps_acknowledged_follow_ups_until_cancelled() {
    use crate::model::{QueuedMessage, SessionStatus};
    let tmp = Scratch::new();
    let state = PersistedState::fresh(tmp.0.clone());
    let mut session = state.sessions[0].clone();
    let id = session.id;
    let turn = session.begin_turn("still preparing");
    session.status = SessionStatus::Connecting;
    let follow_up = QueuedMessage::new("keep this queued");
    session.queued_messages.push(follow_up.clone());
    let save = |client: &DaemonClient, snapshot: &AgentSession| {
        let reply = client
            .request(
                Uuid::nil(),
                Uuid::nil(),
                Command::SaveTaskState {
                    projects: state.projects.clone(),
                    live_session_ids: vec![],
                    sessions: vec![snapshot.clone()],
                    compact_ack: Some(true),
                },
            )
            .unwrap();
        assert!(matches!(reply, ResponsePayload::Ack));
    };
    with_clients(&tmp, |a, _| {
        save(&a, &session);
        // Preparation failed before any prompt reached the provider.
        session.unwind_unstarted_turn(turn);
        session.status = SessionStatus::Idle;
        save(&a, &session);
    });
    with_clients(&tmp, |a, _| {
        let ResponsePayload::Session {
            session: Some(mut saved),
        } = a
            .request(id, Uuid::nil(), Command::HydrateSession { session_id: id })
            .unwrap()
        else {
            panic!("acknowledged queue disappeared on restart")
        };
        assert!(saved.messages.is_empty() && saved.turns.is_empty());
        assert_eq!(saved.queued_messages.len(), 1);
        assert_eq!(saved.queued_messages[0].id, follow_up.id);
        saved.queued_messages.clear();
        save(&a, &saved);
    });
    let store = tmp.store();
    assert!(store.load().unwrap().sessions.is_empty());
    assert_eq!(store.operation_blockers().unwrap(), (0, 0));
    assert!(store.discard_retired_queue(&mut session).unwrap());
    assert!(session.queued_messages.is_empty());
}

#[test]
fn missing_detail_cannot_turn_saved_messages_into_a_blank_draft() {
    let tmp = Scratch::new();
    let mut state = tmp.state();
    let id = state.sessions[0].id;
    tmp.store().save(&mut state).unwrap();
    let db = Connection::open(tmp.0.join("app.db")).unwrap();
    db.execute("DELETE FROM session_details", []).unwrap();
    let store = tmp.store();
    let mut cold = store.load().unwrap();
    let session = cold.session_mut(id).unwrap();
    let read = store.hydrate(session);
    session.title = "metadata only".into();
    store.save(&mut cold).unwrap();
    let count: usize = db
        .query_row("SELECT count(*) FROM messages", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 2);
    assert_eq!(read.unwrap_err().kind(), io::ErrorKind::InvalidData);
    assert!(!cold.sessions[0].detail_loaded);
}

#[test]
fn first_turn_unwind_and_queue_removal_leave_no_phantom_blockers() {
    let tmp = Scratch::new();
    let store = tmp.store();
    let mut state = PersistedState::fresh(tmp.0.clone());
    let id = state.sessions[0].id;
    let turn = state.sessions[0].begin_turn("still preparing");
    state.sessions[0]
        .queued_messages
        .push(crate::model::QueuedMessage::new("cancel me"));
    store.save(&mut state).unwrap();
    let mut stale = state.sessions[0].clone();
    let current = state.session_mut(id).unwrap();
    current.unwind_unstarted_turn(turn);
    current.queued_messages.clear();
    store.save(&mut state).unwrap();
    assert_eq!(store.operation_blockers().unwrap(), (0, 0));
    assert!(store.discard_retired_queue(&mut stale).unwrap());
    assert!(!store.session_head(id).unwrap().deleted);
    // A later prompt may reuse the blank draft's identity.
    state.session_mut(id).unwrap().begin_turn("retry");
    store.save(&mut state).unwrap();
}

#[test]
fn legacy_queue_count_for_a_discarded_draft_does_not_block_updates() {
    let tmp = Scratch::new();
    let mut state = tmp.state();
    state.sessions[0]
        .queued_messages
        .push(crate::model::QueuedMessage::new("pending"));
    let store = tmp.store();
    store.save(&mut state).unwrap();
    assert_eq!(store.operation_blockers().unwrap(), (0, 1));
    // Simulate the orphaned legacy head left by a pre-fix unwind.
    let db = Connection::open(store.path()).unwrap();
    db.execute_batch("DELETE FROM messages; DELETE FROM session_details; DELETE FROM sessions;")
        .unwrap();
    assert_eq!(store.operation_blockers().unwrap(), (0, 0));
}

#[test]
fn legacy_steer_is_retired_before_a_stale_client_can_restore_the_queue() {
    use crate::model::QueuedMessage;
    let tmp = Scratch::new();
    let mut state = tmp.state();
    let session = &mut state.sessions[0];
    let id = session.id;
    session.begin_turn("original");
    session.push_message(MessageRole::Assistant, "before");
    session.push_message(MessageRole::User, "steer");
    session.push_message(MessageRole::Assistant, "after");
    session.finish_active_turn(TurnStatus::Completed);
    session.begin_turn("later question");
    session.finish_active_turn(TurnStatus::Completed);
    for (message, time) in session.messages.iter_mut().zip([4, 6, 8, 10, 12, 14, 16]) {
        message.created_at = time;
    }
    let queued = |time| QueuedMessage {
        created_at: time,
        ..QueuedMessage::new("steer")
    };
    let delivered = queued(12);
    let repeat = queued(13);
    session.queued_messages = vec![delivered, repeat.clone()];
    let stale = session.clone();
    tmp.store().save(&mut state).unwrap();
    let db = Connection::open(tmp.0.join("app.db")).unwrap();
    db.execute("UPDATE session_heads SET write_mode='daemon'", [])
        .unwrap();
    drop(db);

    // The first request after restart can be an offline save, before either
    // client opens the transcript. The server must repair its own copy first.
    with_clients(&tmp, |a, b| {
        a.request(
            Uuid::nil(),
            Uuid::nil(),
            Command::SaveTaskState {
                projects: vec![],
                live_session_ids: vec![],
                sessions: vec![stale.clone()],
                compact_ack: Some(true),
            },
        )
        .unwrap();
        let ResponsePayload::Session {
            session: Some(saved),
        } = b
            .request(id, Uuid::nil(), Command::HydrateSession { session_id: id })
            .unwrap()
        else {
            panic!("missing repaired session")
        };
        assert_eq!(saved.queued_messages.len(), 1);
        assert_eq!(saved.queued_messages[0].id, repeat.id);
        assert_eq!(saved.messages.len(), stale.messages.len());
        assert_eq!(saved.updated_at, stale.updated_at);
    });
    let store = tmp.store();
    let mut cold = store.load().unwrap();
    assert_eq!(store.operation_blockers().unwrap(), (0, 1));
    let mut replay = stale;
    assert!(store.discard_retired_queue(&mut replay).unwrap());
    assert_eq!(replay.queued_messages[0].id, repeat.id);
    let revision = store.session_head(id).unwrap().revision;
    store.hydrate(&mut cold.sessions[0]).unwrap();
    assert_eq!(store.session_head(id).unwrap().revision, revision);
    assert_eq!(cold.sessions[0].queued_messages.len(), 1);
}

#[test]
fn queue_repair_distinguishes_legacy_steers_from_repeated_prompts_and_modern_receipts() {
    use crate::model::QueuedMessage;
    let tmp = Scratch::new();
    let mut state = tmp.state();
    let store = tmp.store();
    store.load().unwrap();
    let s = &mut state.sessions[0];
    s.begin_turn("repeat prompt");
    s.push_message(MessageRole::User, "ambiguous");
    s.push_user_message_with_presentation("expanded", Some("/skill".into()), vec![]);
    for message in &mut s.messages {
        message.created_at = 10;
    }
    let old = |text| QueuedMessage {
        created_at: 9,
        ..QueuedMessage::new(text)
    };
    let mut exact = old("accepted");
    exact.id = s.push_message(MessageRole::User, "accepted");
    s.push_message(MessageRole::User, "modern");
    s.finish_active_turn(TurnStatus::Completed);
    let mut legacy = old("/skill");
    legacy.display_content = Some("/skill".into());
    s.queued_messages = vec![
        old("repeat prompt"),
        old("ambiguous"),
        old("ambiguous"),
        legacy,
        exact,
        QueuedMessage::new("modern"),
        old("answer"),
    ];
    store.save(&mut state).unwrap();
    let mut cold = store.load().unwrap();
    store.hydrate(&mut cold.sessions[0]).unwrap();
    assert_eq!(
        cold.sessions[0]
            .queued_messages
            .iter()
            .map(|q| q.content.as_str())
            .collect::<Vec<_>>(),
        [
            "repeat prompt",
            "ambiguous",
            "ambiguous",
            "modern",
            "answer"
        ]
    );
}

#[test]
fn offline_queue_without_removal_markers_uses_the_committed_transcript() {
    use crate::model::QueuedMessage;
    let tmp = Scratch::new();
    let store = tmp.store();
    let mut state = tmp.state();
    let current = &mut state.sessions[0];
    current.begin_turn("ask");
    current.push_message(MessageRole::User, "already sent");
    for message in &mut current.messages {
        message.created_at = 11;
    }
    current.finish_active_turn(TurnStatus::Completed);
    store.save(&mut state).unwrap();
    let current = &state.sessions[0];
    let mut offline = current.clone();
    offline.messages.last_mut().unwrap().content = "still queued".into();
    for text in ["already sent", "still queued"] {
        offline.queued_messages.push(QueuedMessage {
            created_at: 10,
            ..QueuedMessage::new(text)
        });
    }
    assert!(!store.discard_retired_queue(&mut offline).unwrap());
    assert!(
        store
            .reconcile_incoming_queue(&mut offline, Some(current))
            .unwrap()
    );
    assert_eq!(offline.queued_messages.len(), 1);
    assert_eq!(offline.queued_messages[0].content, "still queued");
}

#[test]
fn failed_steer_repair_keeps_the_original_queue_and_can_retry() {
    let tmp = Scratch::new();
    let mut state = tmp.state();
    let s = &mut state.sessions[0];
    s.begin_turn("ask");
    s.push_message(MessageRole::User, "expanded @file");
    s.finish_active_turn(TurnStatus::Completed);
    for message in &mut s.messages {
        message.created_at = 11;
    }
    s.queued_messages.push(crate::model::QueuedMessage {
        created_at: 10,
        ..crate::model::QueuedMessage::with_presentation(
            "expanded @file",
            Some("typed".into()),
            vec![],
        )
    });
    let store = tmp.store();
    store.save(&mut state).unwrap();
    let db = Connection::open(store.path()).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_repair BEFORE INSERT ON session_events
        BEGIN SELECT RAISE(ABORT, 'write failed'); END;",
    )
    .unwrap();
    let mut cold = store.load().unwrap();
    let session = &mut cold.sessions[0];
    assert!(store.hydrate(session).is_err());
    assert!(!session.detail_loaded);
    assert_eq!(store.operation_blockers().unwrap(), (0, 1));
    assert!(!store.discard_retired_queue(&mut state.sessions[0]).unwrap());
    db.execute_batch("DROP TRIGGER fail_repair").unwrap();
    store.hydrate(session).unwrap();
    assert!(session.queued_messages.is_empty());
    assert_eq!(store.operation_blockers().unwrap(), (0, 0));
}

#[test]
fn cancelled_queue_ids_stay_retired_across_same_second_saves_and_restart() {
    use crate::model::QueuedMessage;
    let tmp = Scratch::new();
    let mut state = tmp.state();
    let cancelled = QueuedMessage::new("same text");
    let first = QueuedMessage::new("same text");
    let second = QueuedMessage::new("another");
    let third = QueuedMessage::new("behind cursor");
    state.sessions[0].queued_messages = vec![cancelled.clone()];
    let original = state.sessions[0].clone();
    let sid = original.id;
    let expected = {
        let store = tmp.store();
        store.save(&mut state).unwrap();
        store.session_head(sid).unwrap().revision
    };
    let save = |client: &DaemonClient, snapshot: AgentSession| {
        let result = client
            .request(
                Uuid::nil(),
                Uuid::nil(),
                Command::SaveTaskState {
                    compact_ack: None,
                    projects: vec![],
                    live_session_ids: vec![],
                    sessions: vec![snapshot],
                },
            )
            .unwrap();
        let ResponsePayload::TaskStateSaved { sessions } = result else {
            panic!("save failed")
        };
        sessions.into_iter().next().unwrap()
    };
    let ids = |s: &AgentSession| s.queued_messages.iter().map(|m| m.id).collect::<Vec<_>>();
    with_clients(&tmp, |a, b| {
        a.request(
            sid,
            Uuid::nil(),
            Command::CommitSession {
                expected_revision: expected,
                session: original.clone(),
            },
        )
        .unwrap();
        let mut cleared = original.clone();
        cleared.queued_messages.clear();
        assert!(save(&a, cleared.clone()).queued_messages.is_empty());
        cleared.queued_messages.push(first.clone());
        assert_eq!(ids(&save(&a, cleared.clone())), [first.id]);
        // Same cursor and timestamp, stale client also added new work.
        let mut stale = original.clone();
        stale.queued_messages.push(second.clone());
        assert_eq!(ids(&save(&b, stale)), [first.id, second.id]);
        let mut behind = original.clone();
        behind.runtime_event_cursor.as_mut().unwrap().sequence -= 1;
        behind.queued_messages.push(third.clone());
        let accepted = save(&b, behind);
        assert_eq!(ids(&accepted), [first.id, second.id, third.id]);
        let mut old = original.clone();
        old.updated_at -= 1;
        old.queued_messages = vec![QueuedMessage::new("obsolete")];
        old.title = "obsolete title".into();
        let saved = save(&a, old);
        assert_eq!(ids(&saved), ids(&accepted));
        assert_eq!(saved.title, accepted.title);
    });
    with_clients(&tmp, |_, b| {
        let saved = save(&b, original.clone());
        assert_eq!(ids(&saved), [first.id, second.id, third.id]);
        let ResponsePayload::SessionHead { revision, .. } =
            b.request(sid, Uuid::nil(), Command::SessionHead).unwrap()
        else {
            panic!()
        };
        assert!(
            b.request(
                sid,
                Uuid::nil(),
                Command::CommitSession {
                    expected_revision: revision,
                    session: original.clone()
                }
            )
            .is_err()
        );
    });
}

#[test]
fn a_failed_queue_removal_does_not_retire_live_entries() {
    let tmp = Scratch::new();
    let store = tmp.store();
    let mut state = tmp.state();
    let mut original = state.sessions[0].clone();
    original
        .queued_messages
        .push(crate::model::QueuedMessage::new("preserve me"));
    state.sessions[0] = original.clone();
    store.save(&mut state).unwrap();
    let db = Connection::open(store.path()).unwrap();
    db.execute_batch("CREATE TRIGGER fail_queue BEFORE INSERT ON session_events BEGIN SELECT RAISE(ABORT,'injected write error'); END;").unwrap();
    let projects = state.projects.clone();
    let mut cleared = original.clone();
    cleared.queued_messages.clear();
    assert!(
        store
            .update_sessions(&mut state, projects.clone(), vec![cleared.clone()], None)
            .is_err()
    );
    assert_eq!(state.sessions[0].queued_messages.len(), 1);
    assert!(!store.discard_retired_queue(&mut original).unwrap());
    db.execute_batch("DROP TRIGGER fail_queue").unwrap();
    store
        .update_sessions(&mut state, projects, vec![cleared], None)
        .unwrap();
    assert!(store.discard_retired_queue(&mut original).unwrap());
    assert!(original.queued_messages.is_empty());
}

#[test]
fn deleting_a_fork_retires_its_response_without_repeating_the_provider_call() {
    let tmp = Scratch::new();
    let mut state = tmp.state();
    let store = tmp.store();
    store.save(&mut state).unwrap();
    let source = &state.sessions[0];
    let child = source
        .fork_through_turn(
            1,
            crate::model::ProviderResumeCursor::Codex {
                thread_id: "fixture".into(),
            },
            "fork",
        )
        .unwrap();
    let id = child.id;
    let command = Command::ForkSessionFromResponse {
        turn_count: 1,
        expected_tail_id: None,
    };
    let op = journal::Operation::new(Uuid::new_v4(), source.id, &command).unwrap();
    store.begin_external(&op).unwrap();
    let repeated = journal::Operation::new(Uuid::new_v4(), source.id, &command).unwrap();
    assert!(store.begin_external(&repeated).is_err());
    let projects = state.projects.clone();
    store
        .update_with_change(
            &mut state,
            projects.clone(),
            vec![child],
            None,
            Some(&journal::Change {
                session_id: id,
                expected: None,
                payload: "{}",
                kind: "fork",
                operation: Some(&op),
                terminal: false,
            }),
        )
        .unwrap();
    assert!(store.session_head(id).unwrap().daemon);
    assert!(
        matches!(store.replay_operation(&op).unwrap(),Some(ResponsePayload::SessionForked{session}) if session.id==id)
    );
    store
        .update_sessions(&mut state, projects, vec![], Some(id))
        .unwrap();
    assert!(store.replay_operation(&op).is_err());
}

#[test]
fn managed_worker_rejects_unknown_or_gapped_migrations_before_modifying_database() {
    for unknown in [false, true] {
        let tmp = Scratch::new();
        let path = tmp.0.join("app.db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(MIGRATIONS_TABLE).unwrap();
        assert_eq!(check_migration_history(&db).unwrap(), 0);
        for &(tag, sql) in &MIGRATIONS[..2] {
            db.execute_batch(sql).unwrap();
            db.execute("INSERT INTO migrations VALUES(?1,0)", [tag])
                .unwrap();
        }
        assert_eq!(check_migration_history(&db).unwrap(), 2);
        let invalid = if unknown {
            "9999_future"
        } else {
            MIGRATIONS[3].0
        };
        db.execute("INSERT INTO migrations VALUES(?1,0)", [invalid])
            .unwrap();
        drop(db);
        let before = fs::read(&path).unwrap();
        let reader = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        assert_eq!(
            check_migration_history(&reader).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        drop(reader);
        let worker = StateStore::managed_existing(path.clone());
        assert_eq!(
            worker.load().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        drop(worker);
        assert_eq!(before, fs::read(&path).unwrap());
        let db = Connection::open(&path).unwrap();
        db.execute("DELETE FROM migrations WHERE tag=?1", [invalid])
            .unwrap();
        drop(db);
        StateStore::managed_existing(path.clone()).load().unwrap();
        let reader = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        assert_eq!(check_migration_history(&reader).unwrap(), MIGRATIONS.len());
    }
}

#[test]
fn equal_cursor_legacy_echo_cannot_reverse_committed_metadata_or_bump_revision() {
    let tmp = Scratch::new();
    let mut state = tmp.state();
    let stale = state.sessions[0].clone();
    let id = stale.id;
    let expected = {
        let store = tmp.store();
        store.save(&mut state).unwrap();
        store.session_head(id).unwrap().revision
    };
    let mut edited = stale.clone();
    edited.title = "acknowledged edit".into();
    edited
        .queued_messages
        .push(crate::model::QueuedMessage::new("keep"));
    with_clients(&tmp, |a, b| {
        a.request(
            id,
            Uuid::nil(),
            Command::CommitSession {
                expected_revision: expected,
                session: edited,
            },
        )
        .unwrap();
        for echo in [stale.list_projection(), stale] {
            let response = b
                .request(
                    Uuid::nil(),
                    Uuid::nil(),
                    Command::SaveTaskState {
                        projects: vec![],
                        live_session_ids: vec![],
                        compact_ack: None,
                        sessions: vec![echo],
                    },
                )
                .unwrap();
            assert!(
                matches!(response,ResponsePayload::TaskStateSaved{sessions} if sessions[0].title=="acknowledged edit" && sessions[0].queued_messages.len()==1)
            );
        }
        assert!(
            matches!(a.request(id,Uuid::nil(),Command::SessionHead).unwrap(),ResponsePayload::SessionHead{revision,..} if revision==expected+1)
        );
    });
}

#[test]
fn child_roster_survives_eviction_restart_and_reused_provider_ids() -> io::Result<()> {
    use super::subagents::ChildChange;
    use crate::model::{BackgroundWorkItem, BackgroundWorkKind, BackgroundWorkStatus as Status};
    let tmp = Scratch::new();
    let store = tmp.store();
    let mut state = tmp.state();
    let sid = state.sessions[0].id;
    let rid = Uuid::new_v4();
    let generation = Uuid::new_v4();
    store.save(&mut state)?;
    let worker = |n: usize| {
        let mut item = BackgroundWorkItem::new(
            BackgroundWorkKind::Subagent,
            n.to_string(),
            "same title",
            Status::Running,
        );
        item.control_id = Some("live-control".into());
        item.can_stop = true;
        item.command = Some(format!("read file {n}"));
        item.role = Some("reviewer".into());
        item.model = Some("worker".into());
        item.output = Some(format!("original {n}"));
        item
    };
    let mut changes = Vec::new();
    for n in 0..64 {
        let mut item = worker(n);
        if n > 0 {
            item.status = Status::Completed;
        }
        changes.push(ChildChange::Upsert(Box::new(item)));
    }
    store.write_subagents(sid, rid, generation, changes)?;
    // An already evicted child can get a late status-only update.
    let late = BackgroundWorkItem::new(BackgroundWorkKind::Subagent, "1", "", Status::Failed);
    store.write_subagents(
        sid,
        rid,
        generation,
        vec![ChildChange::Upsert(Box::new(late))],
    )?;
    let mut replacement = worker(0);
    replacement.output = Some("new incarnation".into());
    let next_generation = Uuid::new_v4();
    store.write_subagents(
        sid,
        rid,
        next_generation,
        vec![ChildChange::Upsert(Box::new(replacement))],
    )?;
    let ResponsePayload::SubagentHistory { entries, .. } =
        store.list_subagents(sid, None, Some(next_generation))?
    else {
        unreachable!()
    };
    assert_eq!(entries[0].item.status, Status::Running);
    assert!(!entries[0].item.can_stop && entries[0].item.control_id.is_none());
    drop(store);
    let store = tmp.store();
    let mut state = store.load()?;
    let mut before = None;
    let mut all = Vec::new();
    loop {
        let ResponsePayload::SubagentHistory {
            entries,
            next_before,
        } = store.list_subagents(sid, before, None)?
        else {
            unreachable!()
        };
        assert!(entries.len() <= 24 && !entries.is_empty());
        all.extend(entries);
        let Some(next) = next_before else { break };
        assert!(before.is_none_or(|old| next < old));
        before = Some(next);
    }
    assert_eq!(all.len(), 65);
    assert!(all.windows(2).all(|pair| pair[0].id > pair[1].id));
    assert!(
        all.iter()
            .all(|r| r.item.output.is_none() && !r.item.can_stop && r.item.control_id.is_none())
    );
    assert_eq!(all[1].item.status, Status::Completed);
    let late = &all[63].item;
    assert_eq!(late.status, Status::Failed);
    assert_eq!(late.command.as_deref(), Some("read file 1"));
    assert_eq!(late.role.as_deref(), Some("reviewer"));
    assert_eq!(late.title, "same title");
    for (record, expected) in [(&all[0], "new incarnation"), (&all[64], "original 0")] {
        assert_eq!(record.item.status, Status::Lost);
        assert_eq!(record.item.command.as_deref(), Some("read file 0"));
        assert_eq!(record.item.role.as_deref(), Some("reviewer"));
        assert_eq!(record.item.model.as_deref(), Some("worker"));
        assert!(
            matches!(store.read_subagent_output(sid,record.id,0)?,ResponsePayload::SubagentOutput{text,..} if text==expected)
        );
        assert!(
            store
                .read_subagent_output(Uuid::new_v4(), record.id, 0)
                .is_err()
        );
    }
    let projects = state.projects.clone();
    store.update_sessions(&mut state, projects, vec![], Some(sid))?;
    assert!(store.read_subagent_output(sid, all[0].id, 0).is_err());
    let db = Connection::open(store.path()).unwrap();
    for table in ["subagent_history", "subagent_output"] {
        assert_eq!(
            db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                .get::<_, u64>(0))
                .unwrap(),
            0
        );
    }
    Ok(())
}

#[test]
fn child_log_pages_seek_utf8_and_replace_snapshots_atomically() -> io::Result<()> {
    use super::subagents::ChildChange;
    use crate::model::{BackgroundWorkItem, BackgroundWorkKind, BackgroundWorkStatus};
    let tmp = Scratch::new();
    let store = tmp.store();
    let mut state = tmp.state();
    let sid = state.sessions[0].id;
    store.save(&mut state)?;
    let rid = Uuid::new_v4();
    let generation = Uuid::new_v4();
    let save = |changes| store.write_subagents(sid, rid, generation, changes);
    let mut child = BackgroundWorkItem::new(
        BackgroundWorkKind::Subagent,
        "a",
        "Worker",
        BackgroundWorkStatus::Running,
    );
    child.output = Some("discard this provisional result".into());
    save(vec![ChildChange::Upsert(Box::new(child.clone()))])?;
    let prefix = "x".repeat(32767);
    let long = "子任务🎯".repeat(60_000);
    child.output = Some(prefix.clone());
    let mut complete = child.clone();
    complete.output = None;
    complete.status = BackgroundWorkStatus::Completed;
    let append = |text: String| ChildChange::Append {
        provider_id: "a".to_owned(),
        text,
    };
    save(vec![
        ChildChange::Upsert(Box::new(child.clone())),
        append(long.clone()),
        ChildChange::Upsert(Box::new(complete)),
        append("结尾".into()),
    ])?;
    let ResponsePayload::SubagentHistory { entries, .. } = store.list_subagents(sid, None, None)?
    else {
        unreachable!()
    };
    assert_eq!(entries.len(), 1);
    let id = entries[0].id;
    let expected = format!("{prefix}{long}结尾");
    assert_eq!(entries[0].output_bytes, expected.len() as u64);
    let db = Connection::open(store.path()).unwrap();
    db.execute_batch("CREATE TRIGGER fail_child BEFORE INSERT ON subagent_output BEGIN SELECT RAISE(ABORT,'disk full'); END").unwrap();
    assert!(save(vec![ChildChange::Upsert(Box::new(child))]).is_err());
    let mut restored = String::new();
    loop {
        let ResponsePayload::SubagentOutput {
            text,
            next_offset,
            total_bytes,
        } = store.read_subagent_output(sid, id, restored.len() as u64)?
        else {
            unreachable!()
        };
        assert!(text.len() <= 32 * 1024 && !text.is_empty());
        assert_eq!(total_bytes, expected.len() as u64);
        restored.push_str(&text);
        let Some(next) = next_offset else { break };
        assert_eq!(next, restored.len() as u64);
    }
    assert_eq!(restored, expected);
    assert!(store.read_subagent_output(sid, id, 32768).is_err());
    assert!(
        store
            .read_subagent_output(sid, id, expected.len() as u64 + 1)
            .is_err()
    );
    assert!(
        matches!(store.read_subagent_output(sid,id,expected.len() as u64)?,ResponsePayload::SubagentOutput{text,next_offset:None,..} if text.is_empty())
    );
    db.execute(
        "DELETE FROM subagent_output WHERE record_id=?1 AND start_byte=32767",
        [id],
    )
    .unwrap();
    assert_eq!(
        store.read_subagent_output(sid, id, 0).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    Ok(())
}
