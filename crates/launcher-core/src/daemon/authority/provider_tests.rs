use super::*;
use crate::driver::DriverControl;
use crate::model::{QueuedMessage, RuntimeMode, TurnStatus};
use launcher_protocol::{TurnContext, WireSessionOptions};

#[derive(Default)]
struct RecordingDriver {
    steers: Mutex<Vec<String>>,
    prompts: Mutex<Vec<String>>,
    mode: Mutex<RuntimeMode>,
}
impl DriverControl for RecordingDriver {
    fn prompt(&self, prompt: String) {
        self.prompts.lock().push(prompt);
    }
    fn supports_steer(&self) -> bool {
        true
    }
    fn steer(&self, prompt: String) {
        self.steers.lock().push(prompt);
    }
    fn cancel(&self) {}
    fn respond(&self, _: String, _: String) {}
    fn apply_options(&self, options: SessionOptions) -> bool {
        if options.model.as_deref() == Some("needs-restart") {
            return false;
        }
        *self.mode.lock() = options.mode;
        true
    }
}

struct Runtime {
    backend: LauncherBackend,
    id: Uuid,
    rid: Uuid,
    driver: Arc<RecordingDriver>,
    sink: EventSink,
    root: PathBuf,
}

impl Runtime {
    fn new(kind: ProviderKind) -> anyhow::Result<Self> {
        let id = Uuid::new_v4();
        let rid = Uuid::new_v4();
        let root = std::env::temp_dir().join(format!("launcher-authority-{id}"));
        std::fs::create_dir(&root)?;
        let backend = LauncherBackend::new(
            DaemonSettingsStore::open(root.join("settings.json"))?,
            StateStore::daemon(root.join("app.db")),
        )?;
        let tasks = &backend.tasks;
        let driver = Arc::new(RecordingDriver::default());
        let options = DriverStartOptions {
            binary: root.join("cli"),
            cwd: root.clone(),
            mode: RuntimeMode::FullAccess,
            model: None,
            reasoning_effort: None,
            service_tier: None,
            context_window: None,
            agent_preset: None,
            computer_use_enabled: false,
            provider_cursor: None,
        };
        tasks.seed(id, kind, &options);
        tasks
            .sessions
            .lock()
            .insert(id, (rid, DriverHandle::from_control(driver.clone())));
        let sink = crate::server::fixture_sink(id, rid);
        Ok(Self {
            backend,
            id,
            rid,
            driver,
            sink,
            root,
        })
    }

    fn submit(&self, mode: RuntimeMode, revision: Option<u64>) -> anyhow::Result<Uuid> {
        let turn_id = Uuid::new_v4();
        self.backend.tasks.submit(
            self.id,
            self.rid,
            Uuid::new_v4(),
            &Command::Prompt {
                prompt: "expanded".into(),
                turn_id: Some(turn_id),
                message_id: Some(Uuid::new_v4()),
                context: Some(Box::new(TurnContext {
                    expected: options(mode),
                    revision,
                    display_content: Some("/typed".into()),
                    attachments: vec![],
                })),
            },
            &self.sink,
        )?;
        Ok(turn_id)
    }

    fn session(&self) -> AgentSession {
        self.backend
            .tasks
            .task_state
            .lock()
            .sessions
            .iter()
            .find(|s| s.id == self.id)
            .unwrap()
            .clone()
    }
    fn steer(&self, turn: Uuid, q: &QueuedMessage) -> anyhow::Result<()> {
        self.backend.tasks.steer(
            self.id,
            self.rid,
            q.id,
            Command::Steer {
                turn_id: Some(turn),
                prompt: q.content.clone(),
                submission: Some(Box::new(q.clone())),
                context: None,
            },
            &self.sink,
        )?;
        Ok(())
    }
    fn emit(&self, event: DriverEvent) -> anyhow::Result<()> {
        let mut batch = vec![];
        self.backend.tasks.settle_steers(self.id, event, &mut batch);
        if batch.is_empty() {
            return Ok(());
        }
        self.backend
            .tasks
            .commit_batch(self.id, &self.sink, &batch, None)
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
fn options(mode: RuntimeMode) -> WireSessionOptions {
    WireSessionOptions {
        mode: encode_enum(mode).unwrap(),
        model: None,
        reasoning_effort: None,
        service_tier: None,
        context_window: None,
    }
}

#[test]
fn all_provider_contracts_check_modes_and_revision_before_delivery() -> anyhow::Result<()> {
    for kind in ProviderKind::ALL {
        let runtime = Runtime::new(kind)?;
        let apply = |mode| {
            runtime
                .backend
                .tasks
                .apply_options(runtime.id, runtime.rid, options(mode))
        };
        if !kind.access_modes().contains(&RuntimeMode::Ask) {
            assert!(apply(RuntimeMode::Ask).is_err());
            assert_eq!(*runtime.driver.mode.lock(), RuntimeMode::FullAccess);
            runtime.submit(RuntimeMode::FullAccess, None)?;
        } else {
            let receipt = apply(RuntimeMode::Ask)?;
            let ResponsePayload::OptionsApplied {
                revision,
                fields,
                applied,
            } = receipt
            else {
                panic!()
            };
            assert!(applied);
            assert_eq!(fields.len(), 1);
            assert!(fields.contains_key("mode"));
            assert!(runtime.submit(RuntimeMode::FullAccess, None).is_err());
            apply(RuntimeMode::FullAccess)?;
            apply(RuntimeMode::Ask)?;
            assert!(runtime.submit(RuntimeMode::Ask, Some(revision)).is_err());
            runtime.submit(RuntimeMode::Ask, Some(revision + 2))?;
        }
        assert_eq!(*runtime.driver.prompts.lock(), ["expanded"]);
        assert_eq!(runtime.session().messages[0].visible_content(), "/typed");
        runtime.emit(DriverEvent::TurnStarted)?;
        runtime.emit(DriverEvent::TurnFinished {
            success: true,
            summary: None,
        })?;
        assert_eq!(runtime.session().turns[0].status, TurnStatus::Completed);
        let mut next = options(RuntimeMode::FullAccess);
        next.model = Some("needs-restart".into());
        assert!(matches!(
            runtime
                .backend
                .tasks
                .apply_options(runtime.id, runtime.rid, next)?,
            ResponsePayload::OptionsApplied { applied: false, .. }
        ));
        assert!(runtime.submit(RuntimeMode::FullAccess, None).is_err());
        // A partial provider update cannot be undone by a second client
        // sending the previous snapshot to the same driver.
        assert!(apply(RuntimeMode::FullAccess).is_err());
        assert_eq!(runtime.driver.prompts.lock().len(), 1);
    }
    Ok(())
}

#[test]
fn identical_and_replayed_steers_do_not_duplicate_or_swap_presentation() -> anyhow::Result<()> {
    let r = Runtime::new(ProviderKind::Cursor)?;
    let turn = r.submit(RuntimeMode::FullAccess, None)?;
    r.emit(DriverEvent::TurnStarted)?;
    r.emit(DriverEvent::TextDelta("before".into()))?;
    let first = QueuedMessage::with_presentation("same", Some("first".into()), vec![]);
    let second = QueuedMessage::with_presentation("same", Some("second".into()), vec![]);
    assert!(r.steer(Uuid::new_v4(), &first).is_err());
    for _ in 0..2 {
        r.steer(turn, &first)?;
        r.steer(turn, &second)?;
    }
    assert_eq!(*r.driver.steers.lock(), ["same"]);
    r.emit(DriverEvent::SteerAccepted {
        message: "same".into(),
    })?;
    r.steer(turn, &first)?;
    r.emit(DriverEvent::TextDelta("after".into()))?;
    let session = r.session();
    assert_eq!(
        session
            .messages
            .iter()
            .map(|m| m.visible_content())
            .collect::<Vec<_>>(),
        ["/typed", "before", "first", "after"]
    );
    assert!(!session.messages[1].streaming);
    assert_eq!(session.messages[2].id, first.id);
    assert_eq!(session.queued_messages.len(), 1);
    assert_eq!(session.queued_messages[0].id, second.id);
    assert!(session.pending_steers.is_none());
    Ok(())
}

#[test]
fn rejected_steer_queues_once_and_unconfirmed_survives_interruption() -> anyhow::Result<()> {
    let r = Runtime::new(ProviderKind::Claude)?;
    let turn = r.submit(RuntimeMode::FullAccess, None)?;
    let accepted = QueuedMessage::new("one");
    let rejected = QueuedMessage::new("two");
    let unknown = QueuedMessage::new("check delivery");
    for q in [&accepted, &rejected, &unknown] {
        r.steer(turn, q)?;
    }
    r.emit(DriverEvent::SteerRejected {
        message: rejected.content.clone(),
        reason: "busy".into(),
    })?;
    r.emit(DriverEvent::SteerAccepted {
        message: accepted.content.clone(),
    })?;
    let mut restored: AgentSession = serde_json::from_slice(&serde_json::to_vec(&r.session())?)?;
    reducer::interrupt(&mut restored);
    assert_eq!(restored.messages.last().unwrap().role, MessageRole::System);
    assert!(
        restored
            .messages
            .last()
            .unwrap()
            .content
            .contains("check delivery")
    );
    assert_eq!(restored.queued_messages.len(), 1);
    assert_eq!(restored.queued_messages[0].id, rejected.id);
    assert!(restored.pending_steers.is_none());
    r.emit(DriverEvent::TurnFinished {
        success: true,
        summary: None,
    })?;
    assert_eq!(r.session().messages.last().unwrap().id, unknown.id);
    assert_eq!(r.session().queued_messages.len(), 1);
    Ok(())
}

#[test]
fn only_resumable_idle_workers_without_pending_work_may_retire() -> anyhow::Result<()> {
    let r = Runtime::new(ProviderKind::Codex)?;
    let tasks = &r.backend.tasks;
    r.submit(RuntimeMode::FullAccess, None)?;
    // A recently booted runner may have less than 30 minutes of clock history.
    let last_active = tasks.seeds.lock()[&r.id].last_active;
    let deadline = last_active + Duration::from_secs(30 * 60);
    assert!(!tasks.may_retire(r.id, deadline));
    r.emit(DriverEvent::TurnFinished {
        success: true,
        summary: None,
    })?;
    assert!(!tasks.may_retire(r.id, deadline));
    r.emit(DriverEvent::Connected {
        provider_cursor: Some(ProviderResumeCursor::from_session_id(
            ProviderKind::Codex,
            "thread".into(),
        )),
    })?;
    assert!(!tasks.may_retire(r.id, deadline - Duration::from_millis(1)));
    assert!(tasks.may_retire(r.id, deadline));
    tasks.task_state.lock().sessions[0]
        .queued_messages
        .push(QueuedMessage::new("later"));
    assert!(!tasks.may_retire(r.id, deadline));
    Ok(())
}

#[test]
fn only_first_nonempty_text_bypasses_the_batch_window() {
    let mut timing = ProviderTiming::default();
    let text = DriverEvent::TextDelta("body".into());
    let id = Uuid::new_v4();
    let observe = |timing: &mut ProviderTiming, event: &DriverEvent| {
        timing.observe(event, ProviderKind::Claude, id, id, None, false)
    };
    observe(&mut timing, &DriverEvent::TurnStarted);
    observe(&mut timing, &DriverEvent::ReasoningDelta("thinking".into()));
    assert!(!timing.first_text(Some(&DriverEvent::TextDelta(String::new()))));
    assert!(timing.first_text(Some(&text)));
    observe(&mut timing, &text);
    observe(&mut timing, &DriverEvent::TurnParked);
    observe(&mut timing, &DriverEvent::TurnStarted);
    assert!(!timing.first_text(Some(&text)));
}

#[test]
fn quiet_turn_report_is_once_per_prompt_and_ignores_idle_drivers() -> anyhow::Result<()> {
    let runtime = Runtime::new(ProviderKind::Codex)?;
    let check = |delay| {
        let mut seeds = runtime.backend.tasks.seeds.lock();
        let seed = seeds.get_mut(&runtime.id).unwrap();
        seed.quiet_event(runtime.rid, seed.last_active + delay)
    };
    assert!(check(MAINTENANCE_INTERVAL).is_none());
    for _ in 0..2 {
        let turn = runtime.submit(RuntimeMode::FullAccess, None)?;
        assert!(check(Duration::from_secs(1)).is_none());
        let event = check(MAINTENANCE_INTERVAL).unwrap();
        assert_eq!(event.turn, Some(turn));
        assert_eq!(event.wait_ms, Some(300_000));
        assert!(check(MAINTENANCE_INTERVAL * 2).is_none());
        runtime.emit(DriverEvent::TurnFinished {
            success: true,
            summary: None,
        })?;
        assert!(check(MAINTENANCE_INTERVAL).is_none());
    }
    Ok(())
}

#[test]
fn diagnostics_for_autonomous_wakes_never_reuse_a_settled_prompt() -> anyhow::Result<()> {
    let runtime = Runtime::new(ProviderKind::Codex)?;
    let turn = runtime.submit(RuntimeMode::FullAccess, None)?;
    let tasks = &runtime.backend.tasks;
    let submitted = || tasks.seeds.lock()[&runtime.id].submitted.map(|(id, _)| id);
    runtime.emit(DriverEvent::TurnStarted)?;
    runtime.emit(DriverEvent::TurnParked)?;
    assert_eq!(submitted(), Some(turn));
    runtime.emit(DriverEvent::TurnStarted)?;
    runtime.emit(DriverEvent::TurnFinished {
        success: true,
        summary: None,
    })?;
    runtime.emit(DriverEvent::TurnStarted)?;
    assert_eq!(submitted(), None);
    assert!(tasks.seeds.lock()[&runtime.id].has_dispatched);
    Ok(())
}

#[test]
fn cursor_retains_origin_until_another_instance_connects() -> anyhow::Result<()> {
    let runtime = Runtime::new(ProviderKind::Codex)?;
    runtime.submit(RuntimeMode::FullAccess, None)?;
    let cursor = Some(ProviderResumeCursor::Codex {
        thread_id: "native-thread".into(),
    });
    runtime.emit(DriverEvent::Connected {
        provider_cursor: cursor.clone(),
    })?;
    let original = runtime.session().provider_instance_id.unwrap();
    let tasks = &runtime.backend.tasks;
    let mut options = tasks.seeds.lock();
    let seed = options.get_mut(&runtime.id).unwrap();
    seed.session.provider_instance_id = Some("new-instance".into());
    drop(options);
    runtime.emit(DriverEvent::ProcessExited)?;
    assert_eq!(
        runtime.session().provider_instance_id.as_ref(),
        Some(&original)
    );
    assert_eq!(runtime.session().provider_cursor, cursor);
    runtime.emit(DriverEvent::Connected {
        provider_cursor: cursor.clone(),
    })?;
    let mut restored = runtime.session().list_projection();
    tasks.task_store.hydrate(&mut restored)?;
    assert_eq!(
        restored.provider_instance_id.as_deref(),
        Some("new-instance")
    );
    assert_eq!(restored.provider_cursor, cursor);
    let db = rusqlite::Connection::open(tasks.task_store.path())?;
    let payload: String = db.query_row(
        "SELECT payload FROM session_events WHERE session_id=?1 ORDER BY seq DESC LIMIT 1",
        [runtime.id.to_string()],
        |row| row.get(0),
    )?;
    let batch: Value = serde_json::from_str(&payload)?;
    let connection = &batch["events"][0];
    assert_eq!(connection["providerInstanceId"], "new-instance");
    assert_eq!(connection["payload"], serde_json::to_value(&cursor)?);
    Ok(())
}

#[test]
fn large_completed_commands_fit_the_live_budget_and_load_in_the_owning_session()
-> anyhow::Result<()> {
    let runtime = Runtime::new(ProviderKind::Codex)?;
    runtime.submit(RuntimeMode::FullAccess, None)?;
    let tasks = &runtime.backend.tasks;
    let raw = "界".repeat(2731);
    let mut item = crate::model::ActivityItem::new(
        Some("command".into()),
        crate::model::ActivityKind::Command,
        "cmd",
        None,
        false,
    )
    .with_output(Some(raw.clone()));
    assert!(ToolOutput::project(&mut item).is_none());
    assert!(item.output_ref.is_none());
    item.complete = true;
    let encode = |item: &crate::model::ActivityItem| -> anyhow::Result<usize> {
        Ok(serde_json::to_vec(&event_to_wire(DriverEvent::RichActivity(item.clone()))?)?.len())
    };
    let before = encode(&item)?;
    let output = ToolOutput::project(&mut item).unwrap();
    let after = encode(&item)?;
    eprintln!("8 KiB command event: {before} -> {after} bytes");
    assert!(after <= 1024 && after * 10 <= before);
    let key = item.output_ref.unwrap();
    tasks.commit_durable(
        runtime.id,
        &runtime.sink,
        &mut [DriverEvent::RichActivity(item)],
        &mut vec![output],
    )?;
    assert_eq!(
        tasks
            .task_store
            .read_tool_output(runtime.id, key)?
            .as_deref(),
        Some(raw.as_str())
    );
    assert!(
        tasks
            .task_store
            .read_tool_output(Uuid::new_v4(), key)?
            .is_none()
    );
    Ok(())
}

#[test]
fn output_eviction_rolls_back_with_journal_and_cache_failures_fall_back_once() -> anyhow::Result<()>
{
    let runtime = Runtime::new(ProviderKind::Codex)?;
    runtime.submit(RuntimeMode::FullAccess, None)?;
    let tasks = &runtime.backend.tasks;
    let store = &tasks.task_store;
    let db = rusqlite::Connection::open(store.path())?;
    let existing = Uuid::new_v4();
    store.store_tool_output(runtime.id, existing, "preserve me")?;
    // Fill the entry budget without allocating 32 MiB of dummy text.
    db.execute(
        "WITH RECURSIVE rows(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM rows WHERE n<511)
         INSERT INTO launcher_tool_outputs(session_id,output_id,bytes,body)
         SELECT ?1, printf('dummy-%d', n), 1, 'x' FROM rows",
        [runtime.id.to_string()],
    )?;
    let raw = "data".repeat(2048);
    let commit = || {
        let mut item = crate::model::ActivityItem::new(
            Some("cmd".into()),
            crate::model::ActivityKind::Command,
            "cmd",
            Some(raw.clone()),
            true,
        )
        .with_output(Some(raw.clone()));
        let output = ToolOutput::project(&mut item).unwrap();
        let output_id = item.output_ref.unwrap();
        let result = tasks.commit_durable(
            runtime.id,
            &runtime.sink,
            &mut [DriverEvent::RichActivity(item)],
            &mut vec![output],
        );
        (result, output_id)
    };
    let before = store.session_head(runtime.id)?.sequence;
    let cursor = runtime.sink.next_cursor().unwrap();
    db.execute_batch("CREATE TRIGGER fail_event BEFORE INSERT ON session_events BEGIN SELECT RAISE(ABORT,'journal failure'); END;")?;
    let (failed, key) = commit();
    assert!(failed.is_err());
    assert_eq!(store.read_tool_output(runtime.id, key)?, None);
    assert_eq!(
        store.read_tool_output(runtime.id, existing)?.as_deref(),
        Some("preserve me")
    );
    assert_eq!(runtime.sink.next_cursor(), Some(cursor));
    assert_eq!(store.session_head(runtime.id)?.sequence, before);
    db.execute_batch("DROP TRIGGER fail_event;
        CREATE TRIGGER fail_cache BEFORE INSERT ON launcher_tool_outputs BEGIN SELECT RAISE(ABORT,'cache failure'); END;")?;
    let (fallback, key) = commit();
    fallback?;
    let session = runtime.session();
    let activity = &session.transcript_blocks.last().unwrap().activities[0];
    assert_eq!(activity.output.as_ref(), Some(&raw));
    assert_eq!(activity.detail.as_ref(), Some(&raw));
    assert_eq!(activity.output_ref, None);
    assert_eq!(store.read_tool_output(runtime.id, key)?, None);
    assert_eq!(store.session_head(runtime.id)?.sequence, before + 1);
    assert_eq!(
        runtime.sink.next_cursor().unwrap().sequence,
        cursor.sequence + 1
    );
    db.execute_batch("DROP TRIGGER fail_cache")?;
    let (success, key) = commit();
    success?;
    assert_eq!(store.read_tool_output(runtime.id, existing)?, None);
    assert_eq!(
        store.read_tool_output(runtime.id, key)?.as_ref(),
        Some(&raw)
    );
    Ok(())
}

#[test]
fn replayed_control_never_clears_a_reused_request_identifier() -> anyhow::Result<()> {
    let r = Runtime::new(ProviderKind::Codex)?;
    r.submit(RuntimeMode::FullAccess, None)?;
    let request_id = Uuid::new_v4();
    let challenge = || DriverEvent::Permission {
        request_id: "a".into(),
        title: "Review".into(),
        detail: String::new(),
        options: vec![crate::model::PermissionOption {
            id: "deny".into(),
            label: "Deny".into(),
            allow: false,
        }],
    };
    let answer = || {
        r.backend.tasks.control(
            r.id,
            r.rid,
            request_id,
            Command::Respond {
                request_id: "a".into(),
                option_id: "deny".into(),
            },
            &r.sink,
        )
    };
    r.emit(challenge())?;
    answer()?;
    assert!(r.backend.tasks.pending_challenges(r.id).is_empty());
    r.emit(challenge())?;
    answer()?;
    assert_eq!(r.backend.tasks.pending_challenges(r.id).len(), 1);
    r.emit(DriverEvent::UserInputRequested {
        request_id: "b".into(),
        questions: vec![],
    })?;
    r.emit(DriverEvent::RequestResolved {
        request_id: "a".into(),
    })?;
    assert_eq!(r.session().status, SessionStatus::Waiting);
    r.emit(DriverEvent::TurnStarted)?;
    r.emit(DriverEvent::TextDelta("parallel output".into()))?;
    assert_eq!(r.session().status, SessionStatus::Waiting);
    assert_eq!(r.backend.tasks.pending_challenges(r.id).len(), 1);
    r.emit(DriverEvent::RequestResolved {
        request_id: "b".into(),
    })?;
    assert_eq!(r.session().status, SessionStatus::Working);
    assert!(r.backend.tasks.pending_challenges(r.id).is_empty());
    Ok(())
}

#[test]
fn offline_followup_uses_captured_transport_and_original_message_id() -> anyhow::Result<()> {
    let r = Runtime::new(ProviderKind::Codex)?;
    let turn = r.submit(RuntimeMode::FullAccess, None)?;
    let q =
        QueuedMessage::with_presentation("template in workspace A", Some("/typed".into()), vec![]);
    r.steer(turn, &q)?;
    r.emit(DriverEvent::SteerRejected {
        message: q.content.clone(),
        reason: "busy".into(),
    })?;
    r.emit(DriverEvent::TurnFinished {
        success: true,
        summary: None,
    })?;
    r.backend.tasks.resume_queue(r.id, r.rid, &r.sink, true)?;
    let session = r.session();
    assert!(session.queued_messages.is_empty());
    assert_eq!(session.messages.last().unwrap().id, q.id);
    assert_eq!(session.messages.last().unwrap().visible_content(), "/typed");
    assert_eq!(
        *r.driver.prompts.lock(),
        ["expanded", "template in workspace A"]
    );
    Ok(())
}

#[test]
fn replaced_checkout_cannot_consume_a_queued_prompt_or_a_fresh_send() -> anyhow::Result<()> {
    let r = Runtime::new(ProviderKind::Codex)?;
    let tasks = &r.backend.tasks;
    let cwd = r.root.join("checkout");
    std::fs::create_dir(&cwd)?;
    {
        let mut seeds = tasks.seeds.lock();
        let seed = seeds.get_mut(&r.id).unwrap();
        seed.cwd = cwd.clone();
        seed.workspace_identity = Some(runtime_start::WorkspaceIdentity::read(&cwd)?);
    }
    let turn = r.submit(RuntimeMode::FullAccess, None)?;
    let q = QueuedMessage::new("queued");
    r.steer(turn, &q)?;
    r.emit(DriverEvent::SteerRejected {
        message: q.content.clone(),
        reason: "busy".into(),
    })?;
    r.emit(DriverEvent::TurnFinished {
        success: true,
        summary: None,
    })?;
    std::fs::write(cwd.join("edited"), "ok")?;
    tasks.validate_workspace(r.id)?;
    std::fs::rename(&cwd, r.root.join("previous"))?;
    std::fs::create_dir(&cwd)?;
    assert!(tasks.resume_queue(r.id, r.rid, &r.sink, true).is_err());
    assert!(r.submit(RuntimeMode::FullAccess, None).is_err());
    assert_eq!(r.driver.prompts.lock().len(), 1);
    assert_eq!(r.session().queued_messages[0].id, q.id);
    Ok(())
}

#[test]
fn disconnect_cannot_send_a_supervised_queue_with_a_full_access_driver() -> anyhow::Result<()> {
    let r = Runtime::new(ProviderKind::Codex)?;
    let turn = r.submit(RuntimeMode::FullAccess, None)?;
    let tasks = &r.backend.tasks;
    let q = QueuedMessage::new("requires review");
    r.steer(turn, &q)?;
    r.emit(DriverEvent::SteerRejected {
        message: q.content.clone(),
        reason: "busy".into(),
    })?;
    r.emit(DriverEvent::TurnFinished {
        success: true,
        summary: None,
    })?;
    tasks.task_state.lock().sessions[0].runtime_mode = RuntimeMode::Ask;
    assert!(tasks.resume_queue(r.id, r.rid, &r.sink, true).is_err());
    assert_eq!(*r.driver.prompts.lock(), ["expanded"]);
    assert_eq!(r.session().queued_messages[0].id, q.id);
    tasks.apply_options(r.id, r.rid, options(RuntimeMode::Ask))?;
    tasks.resume_queue(r.id, r.rid, &r.sink, true)?;
    assert_eq!(*r.driver.prompts.lock(), ["expanded", "requires review"]);
    Ok(())
}

/// The measurement boundary runs from daemon prompt acceptance through
/// durable first text. It excludes model, socket, process and render time.
#[test]
#[ignore = "manual daemon delivery benchmark with a zero-latency mock"]
fn benchmark_first_text_commit() -> anyhow::Result<()> {
    let mut cold = Vec::new();
    let mut warm = Vec::new();
    for _ in 0..24 {
        let r = Runtime::new(ProviderKind::Codex)?;
        let (tx, rx) = crossbeam_channel::unbounded();
        let (_wake, changes) = crossbeam_channel::bounded(1);
        let weak = Arc::downgrade(&r.backend.tasks);
        let quota = r.backend.quota.clone();
        let sink = r.sink.clone();
        let (id, rid) = (r.id, r.rid);
        let worker = std::thread::spawn(move || {
            Authority::forward(
                weak,
                id,
                rid,
                ProviderKind::Codex,
                (rx, changes),
                quota,
                sink,
            )
        });
        for result in [&mut cold, &mut warm] {
            let start = Instant::now();
            r.submit(RuntimeMode::FullAccess, None)?;
            tx.send(DriverEvent::TurnStarted).unwrap();
            tx.send(DriverEvent::TextDelta("body".into())).unwrap();
            loop {
                if r.backend
                    .tasks
                    .task_state
                    .lock()
                    .sessions
                    .iter()
                    .find(|s| s.id == id)
                    .and_then(|s| s.messages.last())
                    .is_some_and(|m| m.streaming && m.content == "body")
                {
                    break;
                }
                assert!(start.elapsed() < Duration::from_secs(3));
                std::thread::sleep(Duration::from_micros(50));
            }
            result.push(start.elapsed().as_micros());
            tx.send(DriverEvent::TurnFinished {
                success: true,
                summary: None,
            })
            .unwrap();
            while r.session().active_turn_id().is_some() {
                assert!(start.elapsed() < Duration::from_secs(3));
                std::thread::sleep(Duration::from_micros(50));
            }
        }
        tx.send(DriverEvent::ProcessExited).unwrap();
        worker.join().unwrap();
    }
    for (kind, mut samples) in [("first", cold), ("warm", warm)] {
        samples.sort_unstable();
        eprintln!(
            "{kind}: n={} first text commit p50={}us p95={}us",
            samples.len(),
            samples[11],
            samples[22]
        );
    }
    Ok(())
}

#[test]
fn queued_promotion_can_retry_then_drain_without_retiring_its_identity() -> anyhow::Result<()> {
    let r = Runtime::new(ProviderKind::Cursor)?;
    let turn = r.submit(RuntimeMode::FullAccess, None)?;
    let tasks = &r.backend.tasks;
    let first = QueuedMessage::new("first");
    let second = QueuedMessage::new("second");
    let reject = |q: &QueuedMessage| {
        r.emit(DriverEvent::SteerRejected {
            message: q.content.clone(),
            reason: "busy".into(),
        })
    };
    for q in [&first, &second] {
        r.steer(turn, q)?;
        reject(q)?;
    }
    let mut session = r.session();
    let receipt = SteerReceipt {
        turn_id: turn,
        submission: first.clone(),
        evidence: None,
        outcome: SteerOutcome::Queued,
        reason: None,
    };
    session.apply_steer_receipt(&receipt);
    assert_eq!(session.queued_messages[0].id, first.id);
    let retry = Uuid::new_v4();
    for _ in 0..2 {
        tasks.steer(
            r.id,
            r.rid,
            retry,
            Command::Steer {
                turn_id: Some(turn),
                prompt: first.content.clone(),
                submission: Some(Box::new(first.clone())),
                context: None,
            },
            &r.sink,
        )?;
    }
    assert_eq!(*r.driver.steers.lock(), ["first", "second", "first"]);
    assert_eq!(r.session().queued_messages.len(), 1);
    reject(&first)?;
    assert!(!tasks.task_store.discard_retired_queue(&mut r.session())?);
    for _ in 0..2 {
        r.emit(DriverEvent::TurnFinished {
            success: true,
            summary: None,
        })?;
        tasks.resume_queue(r.id, r.rid, &r.sink, true)?;
    }
    assert_eq!(*r.driver.prompts.lock(), ["expanded", "second", "first"]);
    assert_eq!(r.session().messages.last().unwrap().id, first.id);
    assert!(tasks.task_store.discard_retired_queue(&mut session)?);
    assert!(session.queued_messages.is_empty());
    Ok(())
}

#[test]
fn late_steer_queues_once_and_unsolicited_echo_cannot_enter_next_turn() -> anyhow::Result<()> {
    let r = Runtime::new(ProviderKind::Pi)?;
    let turn = r.submit(RuntimeMode::FullAccess, None)?;
    let tasks = &r.backend.tasks;
    let q = QueuedMessage::new("after");
    r.emit(DriverEvent::TurnFinished {
        success: true,
        summary: None,
    })?;
    r.steer(turn, &q)?;
    r.steer(turn, &q)?;
    assert!(r.driver.steers.lock().is_empty());
    assert_eq!(r.session().queued_messages.len(), 1);
    tasks.resume_queue(r.id, r.rid, &r.sink, true)?;
    assert_eq!(*r.driver.prompts.lock(), ["expanded", "after"]);
    assert!(r.steer(turn, &QueuedMessage::new("stale")).is_err());
    r.emit(DriverEvent::SteerAccepted {
        message: "after".into(),
    })?;
    assert_eq!(r.session().messages.len(), 2);
    tasks.legacy_steer(r.id, r.rid, "legacy".into())?;
    r.emit(DriverEvent::SteerAccepted {
        message: "legacy".into(),
    })?;
    assert_eq!(r.session().messages.last().unwrap().content, "legacy");
    Ok(())
}

#[test]
fn startup_request_can_be_restored_and_answered_before_first_prompt() -> anyhow::Result<()> {
    let r = Runtime::new(ProviderKind::Codex)?;
    let tasks = &r.backend.tasks;
    r.emit(DriverEvent::Permission {
        request_id: "init".into(),
        title: "Review".into(),
        detail: String::new(),
        options: vec![crate::model::PermissionOption {
            id: "deny".into(),
            label: "Deny".into(),
            allow: false,
        }],
    })?;
    assert_eq!(tasks.pending_challenges(r.id).len(), 1);
    tasks.control(
        r.id,
        r.rid,
        Uuid::new_v4(),
        Command::Respond {
            request_id: "init".into(),
            option_id: "deny".into(),
        },
        &r.sink,
    )?;
    assert!(tasks.pending_challenges(r.id).is_empty());
    assert!(tasks.task_state.lock().sessions.is_empty());
    Ok(())
}

#[test]
fn a_stale_observer_cannot_steer_after_a_permission_change() -> anyhow::Result<()> {
    let r = Runtime::new(ProviderKind::OpenCode)?;
    let turn = r.submit(RuntimeMode::FullAccess, None)?;
    let tasks = &r.backend.tasks;
    tasks.apply_options(r.id, r.rid, options(RuntimeMode::Ask))?;
    let attempt = |mode, revision| {
        let q = QueuedMessage::new("interject");
        tasks.steer(
            r.id,
            r.rid,
            Uuid::new_v4(),
            Command::Steer {
                turn_id: Some(turn),
                prompt: q.content.clone(),
                submission: Some(Box::new(q)),
                context: Some(Box::new(TurnContext {
                    expected: options(mode),
                    revision,
                    display_content: None,
                    attachments: vec![],
                })),
            },
            &r.sink,
        )
    };
    assert!(attempt(RuntimeMode::FullAccess, None).is_err());
    assert!(attempt(RuntimeMode::Ask, Some(0)).is_err());
    assert!(r.driver.steers.lock().is_empty());
    assert!(r.session().pending_steers.is_none());
    attempt(RuntimeMode::Ask, Some(1))?;
    assert_eq!(*r.driver.steers.lock(), ["interject"]);
    Ok(())
}

#[test]
fn cancelled_parked_or_unanswered_turns_cannot_consume_the_queue() -> anyhow::Result<()> {
    for scenario in ["cancel", "park", "permission", "failed", "moved"] {
        let r = Runtime::new(ProviderKind::Codex)?;
        let turn_id = r.submit(RuntimeMode::FullAccess, None)?;
        let tasks = &r.backend.tasks;
        let q = QueuedMessage::new("pending");
        r.steer(turn_id, &q)?;
        r.emit(DriverEvent::SteerRejected {
            message: q.content.clone(),
            reason: "busy".into(),
        })?;
        assert!(tasks.check_restart(r.id, false).is_err());
        match scenario {
            "cancel" => {
                tasks.control(
                    r.id,
                    r.rid,
                    Uuid::new_v4(),
                    Command::CancelTurn { turn_id },
                    &r.sink,
                )?;
            }
            "permission" => {
                r.emit(DriverEvent::Permission {
                    request_id: "permission".into(),
                    title: "Review".into(),
                    detail: String::new(),
                    options: vec![crate::model::PermissionOption {
                        id: "only".into(),
                        label: "Check".into(),
                        allow: false,
                    }],
                })?;
                assert!(
                    tasks
                        .control(
                            r.id,
                            r.rid,
                            Uuid::new_v4(),
                            Command::Respond {
                                request_id: "permission".into(),
                                option_id: "not-offered".into()
                            },
                            &r.sink
                        )
                        .is_err()
                );
                assert_eq!(tasks.pending_challenges(r.id).len(), 1);
            }
            "park" => r.emit(DriverEvent::TurnParked)?,
            "moved" => tasks.task_state.lock().projects[0].path.push("moved"),
            _ => {}
        }
        if scenario != "park" {
            r.emit(DriverEvent::TurnFinished {
                success: scenario != "failed",
                summary: None,
            })?;
        }
        let result = tasks.resume_queue(r.id, r.rid, &r.sink, true);
        if scenario == "moved" {
            assert!(result.is_err());
        } else {
            assert!(!result?);
        }
        if scenario == "cancel" {
            assert_eq!(r.session().turns[0].status, TurnStatus::Interrupted);
        }
        assert_eq!(r.session().queued_messages[0].id, q.id);
        assert_eq!(*r.driver.prompts.lock(), ["expanded"]);
    }
    Ok(())
}

#[test]
fn delayed_cancel_cannot_stop_the_next_turn_on_the_same_provider() -> anyhow::Result<()> {
    let r = Runtime::new(ProviderKind::Codex)?;
    let old = r.submit(RuntimeMode::FullAccess, None)?;
    r.emit(DriverEvent::TurnFinished {
        success: true,
        summary: None,
    })?;
    let new = r.submit(RuntimeMode::FullAccess, None)?;
    let tasks = &r.backend.tasks;
    assert!(
        tasks
            .control(
                r.id,
                r.rid,
                Uuid::new_v4(),
                Command::CancelTurn { turn_id: old },
                &r.sink
            )
            .is_err()
    );
    assert_eq!(r.session().active_turn_id(), Some(new));
    assert!(!tasks.cancelling.lock().contains(&r.id));
    Ok(())
}

#[test]
fn inline_paths_reach_driver_exactly_once_and_missing_files_pause_submission() -> anyhow::Result<()>
{
    use launcher_protocol::attachments::{PathSource, PathTag};
    let rt = Runtime::new(ProviderKind::Codex)?;
    let path = rt.root.join("图 🙂.png");
    let prefix = "对照🙂\n";
    let text = format!("{prefix}{} 修改 @src/", path.display());
    let start = prefix.encode_utf16().count();
    let item = crate::model::MessageAttachment {
        path: path.clone(),
        name: "图 🙂.png".into(),
        mention: path.display().to_string(),
        is_image: true,
        is_dir: false,
        blob_reference: None,
        tag: Some(PathTag {
            id: "tag".into(),
            start,
            end: start + path.to_string_lossy().encode_utf16().count(),
            source: PathSource::Original,
        }),
    };
    let turn = Uuid::new_v4();
    let request = Uuid::new_v4();
    let command = Command::Prompt {
        prompt: text.clone(),
        turn_id: Some(turn),
        message_id: Some(Uuid::new_v4()),
        context: Some(Box::new(TurnContext {
            expected: options(RuntimeMode::FullAccess),
            revision: None,
            display_content: Some(text.clone()),
            attachments: vec![item.clone()],
        })),
    };
    let submit = || {
        rt.backend
            .tasks
            .submit(rt.id, rt.rid, request, &command, &rt.sink)
    };
    assert!(submit().is_err());
    assert!(rt.driver.prompts.lock().is_empty());
    std::fs::write(&path, [0, 255, 1])?;
    submit()?;
    let steer = QueuedMessage::with_presentation(text.clone(), Some(text.clone()), vec![item]);
    rt.steer(turn, &steer)?;
    assert_eq!(*rt.driver.steers.lock(), [text.clone()]);
    std::fs::remove_file(path)?;
    submit()?;
    assert_eq!(*rt.driver.prompts.lock(), [text]);
    Ok(())
}

#[test]
fn an_unobserved_completion_survives_restart_and_old_read_receipts() -> anyhow::Result<()> {
    let r = Runtime::new(ProviderKind::Codex)?;
    let finish = |success| -> anyhow::Result<Uuid> {
        let turn = r.submit(RuntimeMode::FullAccess, None)?;
        r.emit(DriverEvent::TurnFinished {
            success,
            summary: None,
        })?;
        Ok(turn)
    };
    let first = finish(true)?;
    let store = &r.backend.settings;
    let base = store.get();
    let id = r.id.to_string();
    assert_eq!(base.extra["workspace_unread"], serde_json::json!([id]));
    assert_eq!(base.extra["workspace_unread_turns"][&id], first.to_string());
    let reopened = DaemonSettingsStore::open(r.root.join("settings.json"))?;
    assert_eq!(reopened.get(), base);
    drop(reopened);
    let second = finish(true)?;
    let mut ack = base.clone();
    ack.extra
        .insert("workspace_unread".into(), serde_json::json!([]));
    let current = store.patch(&base, &ack)?;
    assert_eq!(
        current.extra["workspace_unread_turns"][&id],
        second.to_string()
    );
    assert_eq!(current.extra["workspace_unread"], serde_json::json!([id]));
    let read = store.patch(&current, &ack)?;
    assert_eq!(read.extra["workspace_unread"], serde_json::json!([]));
    assert!(read.extra["workspace_unread_turns"].get(&id).is_none());
    finish(false)?;
    assert_eq!(store.get(), read);
    Ok(())
}
