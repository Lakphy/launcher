//! Real loopback servers and the same headless state used by Launcher.
//! Run after building the standalone daemon, as in the Rust CI job.
use super::*;
use launcher_client::{
    Command, DaemonReady, ProbeError, ResponsePayload,
    driver::ControlReply,
    persistence::{ComposerDraft, hydrate_session_from},
};
use std::{
    fs,
    io::{BufRead as _, BufReader},
    process::{Child, Command as Process, Stdio},
    thread,
};

struct Sandbox(PathBuf);

impl Sandbox {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("launcher-servers-{}", Uuid::new_v4()));
        fs::create_dir(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Worker(Child);

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn daemon_executable() -> PathBuf {
    std::env::current_exe()
        .unwrap()
        .ancestors()
        .find(|path| {
            path.file_name()
                .is_some_and(|name| name == "debug" || name == "release")
        })
        .expect("Cargo profile directory")
        .join(format!("launcher-daemon{}", std::env::consts::EXE_SUFFIX))
}

fn launch(home: &Path, address: &str, token: &str) -> (Worker, String) {
    let bin = daemon_executable();
    fs::create_dir_all(home).unwrap();
    let mut worker = Worker(
        Process::new(&bin)
            .current_dir(home)
            .args(["--no-background-quota", "--bind", address, "--data-dir"])
            .arg(home)
            .env(launcher_client::DAEMON_TOKEN_ENV, token)
            .env_remove(launcher_client::web_password::WEB_PASSWORD_ENV)
            .env_remove(launcher_client::DESKTOP_CONTROL_ENV)
            .env_remove(launcher_client::computer_use::HOST_KEY_ENV)
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("XDG_CONFIG_HOME", home)
            .env("XDG_DATA_HOME", home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .expect("build launcher-daemon before running the two-daemon test"),
    );
    let stdout = worker.0.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = thread::spawn(move || {
        let _ = tx.send(BufReader::new(stdout).lines().next());
    });
    let line = rx
        .recv_timeout(Duration::from_secs(20))
        .unwrap()
        .unwrap()
        .unwrap();
    reader.join().unwrap();
    let ready: DaemonReady = serde_json::from_str(&line).unwrap();
    assert_eq!(ready.pid, worker.0.id());
    (worker, ready.address)
}

fn until(description: &str, mut check: impl FnMut() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "timeout waiting for {description}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn seed(client: &DaemonClient, project: &Project, sessions: Vec<AgentSession>) {
    client
        .request(
            Uuid::nil(),
            Uuid::nil(),
            Command::SaveTaskState {
                projects: vec![project.clone()],
                sessions,
                live_session_ids: vec![],
                compact_ack: None,
            },
        )
        .unwrap();
}

fn connect(address: &str, token: &str) -> (ServerContext, Startup) {
    let supervisor = DaemonSupervisor::connect_in_background(address, token.into()).unwrap();
    ServerContext::open(ServerKey::new(), supervisor)
}

fn wait_for_catalog(server: &mut ServerContext) {
    until("a catalog from the expected host", || {
        server.next_catalog().is_some()
    });
    server.drain_settings();
}

fn wait_for_receipt(server: &mut ServerContext) {
    until("task save", || {
        server.poll_saves().unwrap();
        !server.store.pending_remote_save(&server.state)
    });
}

fn task(project_id: Uuid, id: Uuid, tag: &str) -> AgentSession {
    let mut session = AgentSession::new(project_id, ProviderKind::Codex);
    session.id = id;
    session.title = format!("task-{tag}");
    session.push_message(MessageRole::User, format!("body-{tag}"));
    session
}

fn save_draft(server: &mut ServerContext, project: Uuid, tag: &str) -> std::io::Result<()> {
    server.composer_drafts.new_sessions.insert(
        project,
        ComposerDraft {
            text: tag.to_owned(),
            ..Default::default()
        },
    );
    server.next_draft_generation();
    let write = server.draft_write();
    write()
}

fn verify(server: &ServerContext, project: Uuid, session: Uuid, tag: &str) {
    let full = hydrate_session_from(&server.daemon.client(), session)
        .unwrap()
        .unwrap();
    let local = server
        .state
        .sessions
        .iter()
        .find(|s| s.id == session)
        .unwrap();
    for row in [local, &full] {
        assert_eq!(row.project_id, project);
        assert_eq!(row.title, format!("task-{tag}"));
        assert_eq!(row.messages[0].content, format!("body-{tag}"));
    }
    let ResponsePayload::ComposerDrafts { drafts } = server
        .daemon
        .client()
        .request(Uuid::nil(), Uuid::nil(), Command::LoadComposerDrafts)
        .unwrap()
    else {
        panic!("expected drafts")
    };
    assert_eq!(drafts.new_sessions[&project].text, tag);
    assert_eq!(server.composer_drafts.new_sessions[&project].text, tag);
}

// Only the provider is simulated. Use identical runtime and request IDs, and
// observe the actual route chosen by the desktop's approval handler.
struct Approval(Sender<String>);
impl driver::DriverControl for Approval {
    fn prompt(
        &self,
        _: String,
        _: Option<Uuid>,
        _: Option<Uuid>,
        _: launcher_protocol::TurnContext,
    ) -> anyhow::Result<ControlReply> {
        unreachable!()
    }
    fn cancel(&self) {}
    fn respond(&self, request: String, option: String) {
        assert_eq!(request, "shared");
        self.0.send(option).unwrap();
    }
}

fn approval(server: &mut ServerContext, session: Uuid, runtime_id: Uuid) -> Receiver<String> {
    let (tx, rx) = unbounded();
    let (_, events) = driver::event_channel(server.event_wake_tx.clone());
    server.install_prepared_driver(
        session,
        PreparedDriver {
            runtime_id,
            events,
            handle: DriverHandle::from_control(Arc::new(Approval(tx))),
        },
    );
    let route = server.runtimes.get_mut(&session).unwrap();
    route.pending_permission = Some(PendingPermission {
        request_id: "shared".into(),
        title: "Allow?".into(),
        detail: String::new(),
        options: vec![],
    });
    rx
}

#[test]
#[ignore = "requires cargo build --locked -p launcher-daemon --bin launcher-daemon"]
fn two_daemons_isolate_writes_replay_and_replacement() {
    let temp = Sandbox::new();
    let root = temp.0.join("workspace");
    fs::create_dir(&root).unwrap();
    let project = Project {
        id: Uuid::new_v4(),
        path: root,
        name: "same".into(),
        created_at: 1,
        projectless: None,
    };
    let session = Uuid::new_v4();
    let deleted = Uuid::new_v4();
    let token = Uuid::new_v4().to_string();
    let home = temp.0.join("a");
    // Only a provider completion on the daemon can create unread state.
    // Start with an existing mark on A and exercise the client's read ACK.
    fs::create_dir(&home).unwrap();
    let mut settings = launcher_client::DaemonSettings::default();
    settings
        .extra
        .insert("workspace_unread".into(), serde_json::json!([session]));
    fs::write(
        home.join("settings.json"),
        serde_json::to_vec(&settings).unwrap(),
    )
    .unwrap();
    let (worker, address) = launch(&home, "127.0.0.1:0", &token);
    let (_other, other_address) = launch(&temp.0.join("b"), "127.0.0.1:0", &token);
    let (mut a, a_start) = connect(&address, &token);
    let (mut b, b_start) = connect(&other_address, &token);
    wait_for_catalog(&mut a);
    wait_for_catalog(&mut b);
    let first = a.connection();
    let second = b.connection();
    assert!(!a.accepts(&second) && !b.accepts(&first));
    let identity = first.client.daemon_info().store_id.unwrap();
    assert_ne!(Some(identity), second.client.daemon_info().store_id);
    // Other writers publish both catalogs before either is drained.
    for endpoint in [&address, &other_address] {
        seed(
            &DaemonClient::connect(endpoint, token.clone()).unwrap(),
            &project,
            vec![],
        );
    }
    for (server, tag) in [(&mut a, "A"), (&mut b, "B")] {
        wait_for_catalog(server);
        assert_eq!(server.state.projects[0].id, project.id);
        assert_eq!(server.state.projects[0].path, project.path);
        server.state.push_session(task(project.id, session, tag));
        server.state.push_session(task(project.id, deleted, "keep"));
        server.save_tasks().unwrap();
    }
    wait_for_receipt(&mut b);
    assert!(a.store.pending_remote_save(&a.state));
    wait_for_receipt(&mut a);
    save_draft(&mut a, project.id, "A").unwrap();
    save_draft(&mut b, project.id, "B").unwrap();
    verify(&a, project.id, session, "A");
    verify(&b, project.id, session, "B");

    // Settings are independent even when both hosts use the same project and provider.
    a.state.pinned_repositories.push(project.path.clone());
    assert!(a.state.unread_sessions.contains(&session));
    assert!(a.state.update_workspace_flags());
    a.save_settings().unwrap();
    until("A settings receipt", || !a.daemon.has_pending_settings());
    assert!(b.state.pinned_repositories.is_empty() && b.state.unread_sessions.is_empty());
    assert!(!b.daemon.settings().extra.contains_key("workspace_unread"));

    let runtime = Uuid::new_v4();
    let approvals_a = approval(&mut a, session, runtime);
    let approvals_b = approval(&mut b, session, runtime);
    assert!(!a.respond_permission(session, "obsolete".into(), "deny".into()));
    assert!(a.respond_permission(session, "shared".into(), "allow".into()));
    assert_eq!(approvals_a.try_recv().unwrap(), "allow");
    assert!(approvals_b.is_empty());
    a.daemon.report_command_error(session, "A-only".into());
    assert_eq!(
        a_start.errors.try_recv().unwrap(),
        (session, "A-only".into())
    );
    assert!(b_start.errors.try_recv().is_err());
    // Force a full read over deliberately stale, clean local data. B's
    // matching request survives recovery, even with identical runtime IDs.
    a.state
        .sessions
        .iter_mut()
        .find(|s| s.id == session)
        .unwrap()
        .messages[0]
        .content = "stale".into();
    wait_for_catalog(&mut a);
    verify(&a, project.id, session, "A");
    verify(&b, project.id, session, "B");
    assert!(b.runtimes[&session].pending_permission.is_some());
    assert!(b.next_catalog().is_none());

    drop(worker);
    until("A disconnect", || first.client.is_disconnected());
    let (worker, _) = launch(&home, &address, &token);
    until("A reconnect", || {
        a.next_catalog().is_some_and(|c| c.reconnected.is_some())
    });
    a.drain_settings();
    assert!(a.state.unread_sessions.contains(&session));
    assert_eq!(a.state.pinned_repositories, [project.path.clone()]);
    assert!(b.state.pinned_repositories.is_empty() && b.state.unread_sessions.is_empty());
    a.state.unread_sessions.remove(&session);
    assert!(a.state.update_workspace_flags());
    a.save_settings().unwrap();
    until("A read receipt", || !a.daemon.has_pending_settings());
    assert_eq!(
        a.daemon.settings().extra["workspace_unread"],
        serde_json::json!([])
    );
    assert!(!b.daemon.settings().extra.contains_key("workspace_unread"));
    assert!(!a.accepts(&first));
    assert_ne!(
        first.client.daemon_info().epoch,
        a.daemon.client().daemon_info().epoch
    );
    assert_eq!(Some(identity), a.daemon.client().daemon_info().store_id);
    verify(&a, project.id, session, "A");
    assert!(b.accepts(&second));
    assert!(b.respond_permission(session, "shared".into(), "deny".into()));
    assert_eq!(approvals_b.try_recv().unwrap(), "deny");

    // Swap A's database, keeping both the endpoint and token unchanged.
    // The original context must keep its dirty edits, deletion and draft.
    drop(worker);
    until("A offline", || a.daemon.client().is_disconnected());
    a.state.session_mut(session).unwrap().title = "pending".into();
    a.state.sessions.retain(|s| s.id != deleted);
    a.queue_removal(deleted).unwrap();
    a.save_tasks().unwrap();
    assert!(save_draft(&mut a, project.id, "unsent").is_err());
    let (_replacement, _) = launch(&temp.0.join("replacement"), &address, &token);
    let replacement = DaemonClient::connect(&address, token.clone()).unwrap();
    assert_ne!(replacement.daemon_info().store_id, Some(identity));
    until("A identity refusal", || {
        a.daemon.connection_error() == Some(ProbeError::InstanceMismatch)
    });
    assert!(a.daemon.client().is_disconnected());
    assert!(a.next_catalog().is_none());
    let ResponsePayload::TaskState {
        projects, sessions, ..
    } = replacement
        .request(Uuid::nil(), Uuid::nil(), Command::LoadTaskState)
        .unwrap()
    else {
        panic!("expected task state")
    };
    assert!(projects.is_empty() && sessions.is_empty());
    seed(
        &replacement,
        &project,
        vec![task(project.id, deleted, "replacement")],
    );
    assert!(smol::block_on(a.flush_tasks()).is_err());
    assert!(a.store.pending_remote_save(&a.state));
    assert!(save_draft(&mut a, project.id, "still unsent").is_err());
    assert!(
        !a.composer_draft_store
            .saved_through(a.composer_draft_save_generation)
    );
    assert!(
        hydrate_session_from(&replacement, session)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        hydrate_session_from(&replacement, deleted)
            .unwrap()
            .unwrap()
            .title,
        "task-replacement"
    );
    let ResponsePayload::ComposerDrafts { drafts } = replacement
        .request(Uuid::nil(), Uuid::nil(), Command::LoadComposerDrafts)
        .unwrap()
    else {
        panic!("expected drafts")
    };
    assert!(drafts.new_sessions.is_empty());
    assert!(b.accepts(&second));
    verify(&b, project.id, session, "B");
    b.queue_removal(deleted).unwrap();
    wait_for_receipt(&mut b);
    assert!(
        hydrate_session_from(&second.client, deleted)
            .unwrap()
            .is_none()
    );
    assert!(a.store.pending_remote_save(&a.state));
}

mod editor;
mod git;
mod terminals;

#[test]
#[ignore = "requires cargo build --locked -p launcher-daemon --bin launcher-daemon"]
fn two_daemons_isolate_registry_resources_notifications_and_exit() {
    use registry::{Connections, SessionKey};

    let temp = Sandbox::new();
    let path = temp.0.join("shared");
    fs::create_dir(&path).unwrap();
    let project = Project {
        id: Uuid::new_v4(),
        path: path.clone(),
        name: "shared".into(),
        created_at: 1,
        projectless: None,
    };
    let session_id = Uuid::new_v4();
    let token = Uuid::new_v4().to_string();
    let home = temp.0.join("a");
    let (worker, address) = launch(&home, "127.0.0.1:0", &token);
    let (_other, peer) = launch(&temp.0.join("b"), "127.0.0.1:0", &token);
    let mut registry = Connections::default();
    let first = ServerKey::new();
    let second = ServerKey::new();
    for (key, endpoint, tag) in [(first, &address, "A"), (second, &peer, "B")] {
        let client = DaemonClient::connect(endpoint, token.clone()).unwrap();
        seed(&client, &project, vec![task(project.id, session_id, tag)]);
        let (mut server, startup) = registry
            .connect(key, || {
                DaemonSupervisor::connect_in_background(endpoint, token.clone())
            })
            .unwrap()
            .unwrap();
        assert!(
            registry
                .connect(key, || panic!("duplicate subscription during open"))
                .unwrap()
                .is_none()
        );
        wait_for_catalog(&mut server);
        registry.bind(key, (RefCell::new(server), startup));
        assert!(
            registry
                .connect(key, || panic!("duplicate supervisor"))
                .unwrap()
                .is_none()
        );
    }
    let target = SessionKey {
        server: first,
        session_id,
    };
    let tag = target.notification_tag();
    let other_tag = SessionKey {
        server: second,
        session_id,
    }
    .notification_tag();
    assert_ne!(tag, other_tag);
    let mut a = registry.get(first).unwrap().0.borrow_mut();
    let mut b = registry.get(second).unwrap().0.borrow_mut();
    let original = a.applied_connection();
    let unchanged = b.applied_connection();
    let input = temp.0.join("upload.txt");
    fs::write(&input, "attachment-A").unwrap();
    let old_git = git::exercise(&mut a, &mut b, &path);
    let pending = terminals::exercise(&mut a, &mut b, &path);
    editor::exercise(&mut a, &mut b, &path);
    let mut plan = quit::ExitPlan::default();
    plan.include(&a, false, 0);
    plan.include(&b, false, 0);
    assert!(plan.pending() && plan.child.is_none());
    drop((a, b));

    // Dispatch from A, focus B, and only then consume the upload receipt.
    let upload_a = thread::scope(|scope| {
        let receipt = scope.spawn(|| composer::upload_file(&original, &input));
        registry.focus(second);
        receipt.join().unwrap()
    });
    assert!(upload_a.starts_with(&home));
    assert_eq!(registry.focused().unwrap().0.borrow().key(), second);
    assert_eq!(registry.notification(&tag), Some(target));
    assert!(
        registry
            .notification(&format!("launcher-task:{session_id}"))
            .is_none()
    );
    let mut a = registry.get(target.server).unwrap().0.borrow_mut();
    let mut b = registry.get(second).unwrap().0.borrow_mut();
    assert!(original.session_exists(target.session_id));
    assert_eq!(
        hydrate_session_from(&a.connection().client, session_id)
            .unwrap()
            .unwrap()
            .title,
        "task-A"
    );
    assert_eq!(
        hydrate_session_from(&b.connection().client, session_id)
            .unwrap()
            .unwrap()
            .title,
        "task-B"
    );
    fs::write(&input, "attachment-B").unwrap();
    let upload_b = composer::upload_file(&unchanged, &input);
    assert_ne!(upload_a, upload_b);
    assert_eq!(fs::read_to_string(&upload_b).unwrap(), "attachment-B");
    assert_eq!(fs::read_to_string(&upload_a).unwrap(), "attachment-A");
    drop(worker);
    until("A goes offline", || original.client.is_disconnected());
    assert!(b.accepts(&unchanged));
    assert!(!a.accepts(&unchanged));
    assert!(unchanged.session_exists(session_id));
    let (_replacement, _) = launch(&home, &address, &token);
    until("A reconnect", || {
        a.next_catalog().is_some_and(|c| c.reconnected.is_some())
    });
    assert!(!a.accepts(&original));
    assert!(a.applied_connection().can_resume_editor(&original));
    assert!(!b.applied_connection().can_resume_editor(&original));
    assert!(b.accepts(&unchanged));
    git::after_reconnect(&mut a, &mut b, &path, old_git);
    terminals::after_reconnect(&mut a, &mut b, &path, pending);
    editor::after_reconnect(&mut a, &mut b, &path);

    // A parked editor alone must participate in the app's decision, with
    // B still focused. Flushing takes one owned future per host.
    let mut clean = quit::ExitPlan::default();
    clean.include(&a, false, 0);
    clean.include(&b, false, 0);
    assert!(!clean.pending());
    let mut dirty = quit::ExitPlan::default();
    dirty.include(&a, true, 1);
    dirty.include(&b, false, 0);
    assert!(dirty.pending() && dirty.child.is_none());
    for (host, value) in [(&mut *a, "A"), (&mut *b, "B")] {
        host.composer_drafts.new_sessions.insert(
            project.id,
            ComposerDraft {
                text: value.to_owned(),
                ..Default::default()
            },
        );
        host.next_draft_generation();
    }
    smol::block_on(futures::future::join_all([
        a.flush_on_quit(),
        b.flush_on_quit(),
    ]));
    for (host, value) in [(&*a, "A"), (&*b, "B")] {
        let ResponsePayload::ComposerDrafts { drafts } = host
            .daemon
            .client()
            .request(Uuid::nil(), Uuid::nil(), Command::LoadComposerDrafts)
            .unwrap()
        else {
            panic!("expected drafts")
        };
        assert_eq!(drafts.new_sessions[&project.id].text, value);
    }
    drop((a, b));
    drop(registry.disconnect(first).unwrap());
    assert!(registry.notification(&tag).is_none());
    assert_eq!(registry.notification(&other_tag).unwrap().server, second);
    assert_eq!(registry.focused().unwrap().0.borrow().key(), second);
    assert!(unchanged.session_exists(session_id));
    drop(registry);
    for endpoint in [address, peer] {
        let live = DaemonClient::connect(&endpoint, token.clone()).unwrap();
        assert!(hydrate_session_from(&live, session_id).unwrap().is_some());
    }
}

#[cfg(unix)]
#[test]
#[ignore = "requires cargo build --locked -p launcher-daemon --bin launcher-daemon"]
fn two_daemons_drain_only_the_desktop_child() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    // Run the production spawn + owner control protocol, but direct the
    // executable to an isolated store even on debug builds with fixed paths.
    let temp = Sandbox::new();
    let child_home = temp.0.join("child");
    fs::create_dir(&child_home).unwrap();
    symlink(daemon_executable(), temp.0.join("binary")).unwrap();
    let wrapper = temp.0.join("start");
    fs::write(
        &wrapper,
        r#"#!/bin/sh
set -eu
root=${0%/*}
export HOME="$root/child" XDG_CONFIG_HOME="$root/child" XDG_DATA_HOME="$root/child"
cd "$HOME"
exec "$root/binary" "$@" --no-background-quota --data-dir "$HOME"
"#,
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();

    let token = Uuid::new_v4().to_string();
    let (_other, address) = launch(&temp.0.join("external"), "127.0.0.1:0", &token);
    let remote = ServerKey::new();
    let mut registry = registry::Connections::default();
    let (mut local, startup) = registry
        .connect(ServerKey::LOCAL, || {
            DaemonSupervisor::spawn_configured(&wrapper, false, Default::default())
        })
        .unwrap()
        .unwrap();
    // A fresh desktop has staged its initial local project and blank task.
    // Check the pending state and let that normal first write settle.
    assert!(local.has_unsynced_work());
    local.save_tasks().unwrap();
    wait_for_receipt(&mut local);
    let child = local.connection().client;
    registry.bind(ServerKey::LOCAL, (local, startup));
    let (mut external, startup) = registry
        .connect(remote, || {
            DaemonSupervisor::connect_in_background(&address, token.clone())
        })
        .unwrap()
        .unwrap();
    wait_for_catalog(&mut external);
    let peer = external.connection().client;
    registry.bind(remote, (external, startup));
    registry.focus(remote);

    let mut plan = quit::ExitPlan::default();
    for (_, (server, _)) in registry.iter() {
        plan.include(server, false, 0);
    }
    assert!(!plan.pending());
    let owner = plan.child.unwrap();
    assert!(owner.client().same_connection(&child));
    assert!(!owner.client().same_connection(&peer));
    let launcher_client::ChildShutdown::Ready(guard) = owner.drain_child(&[]).unwrap() else {
        panic!("idle child was not ready")
    };
    guard.commit();
    drop(owner);
    drop(registry);
    until("only the desktop child shut down", || {
        child.is_disconnected()
    });
    assert!(child_home.join("app.db").is_file());
    assert!(matches!(
        peer.request(Uuid::nil(), Uuid::nil(), Command::GetSettings),
        Ok(ResponsePayload::Settings { .. })
    ));
    assert!(DaemonClient::connect(&address, token).is_ok());
}
