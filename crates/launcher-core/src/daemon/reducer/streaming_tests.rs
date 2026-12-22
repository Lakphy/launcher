use super::*;
use crate::model::RuntimeEventCursor;
use crate::persistence::journal::Change;
use rusqlite::Connection;
use std::time::{Duration, Instant};

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("launcher-stream-{}", Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn store(&self) -> StateStore {
        StateStore::daemon(self.0.join("app.db"))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn commit(
    store: &StateStore,
    state: &mut PersistedState,
    events: &[DriverEvent],
) -> anyhow::Result<Duration> {
    let session = &state.sessions[0];
    let mut cursor = session
        .runtime_event_cursor
        .unwrap_or_else(|| RuntimeEventCursor {
            runtime_id: Uuid::new_v4(),
            epoch: Uuid::new_v4(),
            sequence: 0,
        });
    cursor.sequence += events.len() as u64;
    let wire = events
        .iter()
        .cloned()
        .map(event_to_wire)
        .collect::<anyhow::Result<Vec<_>>>()?;
    let payload = serde_json::to_string(&json!({"cursor":cursor,"events":wire}))?;
    let change = Change {
        session_id: session.id,
        expected: None,
        payload: &payload,
        kind: "provider",
        operation: None,
        terminal: false,
    };
    let start = Instant::now();
    store.apply_runtime(state, 0, &change, events, &[], |s| {
        for event in events {
            apply(s, event)?;
        }
        s.runtime_event_cursor = Some(cursor);
        Ok(())
    })?;
    Ok(start.elapsed())
}

fn assert_projection(db: &Connection, session: &AgentSession) -> anyhow::Result<()> {
    let (data, updated_at): (String, u64) = db.query_row(
        "SELECT data, s.updated_at FROM session_details d JOIN sessions s ON d.session_id=s.id",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut expected = serde_json::to_value(session)?;
    expected.as_object_mut().unwrap().remove("messages");
    assert_eq!(serde_json::from_str::<serde_json::Value>(&data)?, expected);
    let sequence: u64 = db.query_row(
        "SELECT json_extract(data, '$.runtime_event_cursor.sequence')
         FROM session_details WHERE typeof(data)='text' AND json_valid(data)",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(sequence, session.runtime_event_cursor.unwrap().sequence);
    assert_eq!(updated_at, session.updated_at);
    Ok(())
}

#[test]
fn reasoning_separators_do_not_split_persisted_answers() -> anyhow::Result<()> {
    let tmp = Scratch::new();
    let store = tmp.store();
    let mut state = PersistedState::fresh(tmp.0.clone());
    state.sessions[0].begin_turn("question");
    for event in [
        DriverEvent::TurnStarted,
        DriverEvent::ReasoningDelta("first".into()),
        DriverEvent::ReasoningDelta("\n\n".into()),
        DriverEvent::ReasoningDelta("second".into()),
        DriverEvent::TextDelta("前半句".into()),
        DriverEvent::ReasoningDelta("\n\n".into()),
        DriverEvent::TextDelta("后半句".into()),
        DriverEvent::ReasoningDelta("review".into()),
        DriverEvent::TextDelta("answer".into()),
        DriverEvent::TurnFinished {
            success: true,
            summary: None,
        },
    ] {
        commit(&store, &mut state, &[event])?;
    }
    drop(store);
    let store = tmp.store();
    let mut cold = store.load()?;
    let session = &mut cold.sessions[0];
    store.hydrate(session)?;
    assert_eq!(
        session
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>(),
        ["question", "前半句后半句", "answer"]
    );
    assert_eq!(
        session
            .transcript_blocks
            .iter()
            .map(|b| {
                (
                    b.after_message,
                    b.activities[0].reasoning.as_ref().unwrap().content.as_str(),
                )
            })
            .collect::<Vec<_>>(),
        [(1, "first\n\nsecond"), (2, "review")]
    );
    Ok(())
}

#[test]
fn text_append_preserves_history_and_rolls_back_with_journal() -> anyhow::Result<()> {
    let tmp = Scratch::new();
    let store = tmp.store();
    let mut state = PersistedState::fresh(tmp.0.clone());
    let s = &mut state.sessions[0];
    let id = s.id;
    s.provider_instance_id = Some("original-instance".into());
    s.provider_cursor = Some(ProviderResumeCursor::Codex {
        thread_id: "original-thread".into(),
    });
    s.begin_turn("question");
    apply(s, &DriverEvent::TurnStarted)?;
    apply(s, &DriverEvent::ReasoningDelta("界".repeat(5000)))?;
    store.save(&mut state)?;
    let db = Connection::open(store.path())?;
    commit(&store, &mut state, &[DriverEvent::TextDelta("初".into())])?;
    assert_eq!(state.sessions[0].messages.len(), 2);
    assert!(state.sessions[0].transcript_blocks[0].activities[0].complete);
    // Exercise both timestamp and sequence digit growth deterministically.
    state.sessions[0].updated_at = 9;
    state.sessions[0]
        .runtime_event_cursor
        .as_mut()
        .unwrap()
        .sequence = 9;
    state.mark_session_dirty(id);
    store.save(&mut state)?;
    db.execute_batch("CREATE TRIGGER no_rewrite BEFORE UPDATE ON session_details BEGIN SELECT RAISE(ABORT,'full rewrite'); END;")?;
    let delta = DriverEvent::TextDelta("续🙂".into());
    commit(&store, &mut state, std::slice::from_ref(&delta))?;
    assert_projection(&db, &state.sessions[0])?;
    let head = store.session_head(id)?;
    db.execute_batch("CREATE TRIGGER fail_write BEFORE INSERT ON session_events BEGIN SELECT RAISE(ABORT,'journal failure'); END;")?;
    assert!(commit(&store, &mut state, std::slice::from_ref(&delta)).is_err());
    assert_eq!(store.session_head(id)?.sequence, head.sequence);
    store.hydrate(&mut state.sessions[0])?;
    assert_projection(&db, &state.sessions[0])?;
    assert_eq!(state.sessions[0].messages[1].content, "初续🙂");
    db.execute_batch("DROP TRIGGER fail_write;")?;
    // The rollback must not have advanced the in-memory fingerprint either.
    commit(&store, &mut state, &[delta])?;
    assert_eq!(store.session_head(id)?.sequence, head.sequence + 1);
    assert_projection(&db, &state.sessions[0])?;
    drop(db);
    drop(store);
    let reopened = tmp.store();
    let mut cold = reopened.load()?;
    reopened.hydrate(&mut cold.sessions[0])?;
    assert_eq!(
        serde_json::to_value(&cold.sessions[0])?,
        serde_json::to_value(&state.sessions[0])?
    );
    Ok(())
}

#[test]
fn legacy_details_cold_index_and_mixed_batches_use_full_projection() -> anyhow::Result<()> {
    let tmp = Scratch::new();
    let store = tmp.store();
    let mut state = PersistedState::fresh(tmp.0.clone());
    state.sessions[0].begin_turn("hello");
    commit(
        &store,
        &mut state,
        &[DriverEvent::TurnStarted, DriverEvent::TextDelta("a".into())],
    )?;
    let db = Connection::open(store.path())?;
    db.execute_batch("UPDATE session_details SET data=json(data);
        CREATE TABLE rewrites(id INTEGER PRIMARY KEY);
        CREATE TRIGGER count_rewrite BEFORE UPDATE ON session_details BEGIN INSERT INTO rewrites VALUES(NULL); END;")?;
    let delta = DriverEvent::TextDelta("b".into());
    commit(&store, &mut state, std::slice::from_ref(&delta))?;
    assert_projection(&db, &state.sessions[0])?;
    drop(store);
    let store = tmp.store();
    let mut state = store.load()?;
    store.hydrate(&mut state.sessions[0])?;
    commit(&store, &mut state, std::slice::from_ref(&delta))?;
    // An older or newer SQLite layout might index the JSON. Incremental
    // I/O then refuses a writable handle, but the standard writer works.
    db.execute_batch("CREATE INDEX detail_content ON session_details(data)")?;
    commit(&store, &mut state, std::slice::from_ref(&delta))?;
    db.execute_batch("DROP INDEX detail_content")?;
    commit(
        &store,
        &mut state,
        &[delta, DriverEvent::ReasoningDelta("reason".into())],
    )?;
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM rewrites", [], |r| r.get::<_, u32>(0))?,
        4
    );
    assert_projection(&db, &state.sessions[0])?;
    assert_eq!(state.sessions[0].messages[1].content, "abbbb");
    Ok(())
}

#[test]
#[ignore = "manual streaming persistence benchmark"]
fn provider_review_history_cost() -> anyhow::Result<()> {
    for n in [10, 100, 1000] {
        for tools in [false, true] {
            let tmp = Scratch::new();
            let store = tmp.store();
            let mut state = PersistedState::fresh(tmp.0.clone());
            let s = &mut state.sessions[0];
            for _ in 0..n {
                s.begin_turn("u".repeat(64));
                if tools {
                    apply(
                        s,
                        &DriverEvent::Activity {
                            id: Some("demo".into()),
                            kind: ActivityKind::Command,
                            title: "test".into(),
                            detail: Some("d".repeat(1024)),
                            complete: true,
                        },
                    )?;
                }
                s.push_message(MessageRole::Assistant, "a".repeat(256));
                s.finish_active_turn(TurnStatus::Completed);
            }
            s.begin_turn("next");
            apply(s, &DriverEvent::TurnStarted)?;
            store.save(&mut state)?;
            let mut elapsed = Vec::new();
            for sequence in 1..=110 {
                let dt = commit(
                    &store,
                    &mut state,
                    &[DriverEvent::TextDelta("x".repeat(32))],
                )?;
                if sequence > 10 {
                    elapsed.push(dt);
                }
            }
            elapsed.sort_unstable();
            eprintln!(
                "HISTORY turns={n} tools={tools} p50={:?} p95={:?}",
                elapsed[49], elapsed[94]
            );
        }
    }
    Ok(())
}
