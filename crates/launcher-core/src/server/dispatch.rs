//! Fixed worker pools. Each queued request owns its backend reference until
//! completion. Sleeping workers own only queue state, including during shutdown.

use super::{
    Backend, Command, Hub, Outbox, Request, ResponseOutcome, RpcError, command_targets_runtime,
    enqueue_response, process_request,
};
use crate::daemon::discovery::{self, Key};
use launcher_protocol::WorkspaceOperation;
use parking_lot::{Condvar, Mutex};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use uuid::Uuid;

// Ordinary clients wait 120s. Allow Git its 90s operation budget plus
// discovery and delivery even when unrelated jobs were queued first.
const WORKSPACE_QUEUE_LIMIT: Duration = Duration::from_secs(10);
const MIB: usize = 1024 * 1024;
pub(super) const BACKGROUND_WORKERS: usize = 3;
pub(super) const MAX_SESSION_WAITING: usize = 64;
const OVERLOADED: &str = launcher_protocol::REQUEST_QUEUE_FULL;

pub(super) struct RequestDispatcher {
    backend: Arc<dyn Backend>,
    hub: Arc<Hub>,
    admission: Mutex<Admission>,
    // Each accepted save keeps one sender until its backend operation
    // finishes. This lock is independent of maintenance's backend checks.
    save_permit: Mutex<Option<crossbeam_channel::Sender<()>>>,
    saves_done: crossbeam_channel::Receiver<()>,
    started: std::sync::Once,
    quick: Pool,
    persistence: Pool,
    drafts: Pool,
    background: Pool,
    runtime: Pool,
}

#[derive(Default)]
struct Admission {
    closed: bool,
    transfers: usize,
}

// A short-lived, authenticated attachment socket has no Hub subscription.
// Keep it visible to drain even during receipt of a partial WebSocket frame
// and while the last response is still being flushed.
pub(super) struct Transfer<'a>(&'a Mutex<Admission>);

impl Drop for Transfer<'_> {
    fn drop(&mut self) {
        self.0.lock().transfers -= 1;
    }
}

impl RequestDispatcher {
    pub(super) fn new(backend: Arc<dyn Backend>, hub: Arc<Hub>) -> io::Result<Self> {
        let (save_permit, saves_done) = crossbeam_channel::bounded(0);
        Ok(Self {
            backend,
            hub,
            admission: Mutex::default(),
            save_permit: Mutex::new(Some(save_permit)),
            saves_done,
            started: std::sync::Once::new(),
            quick: Pool::new("quick", 2, 128, 8 * MIB)?,
            persistence: Pool::new("persistence", 1, 64, 64 * MIB)?,
            drafts: Pool::new("drafts", 1, 64, 64 * MIB)?,
            background: Pool::new("background", BACKGROUND_WORKERS, 64, 64 * MIB)?,
            runtime: Pool::new("runtime", 4, 256, 64 * MIB)?,
        })
    }

    // No worker ever sends on this channel. Dropping the last permit wakes
    // the listener even after a panic or a lost connection. All saves share
    // one deadline, regardless of queue length or the order they complete.
    pub(super) fn finish_saves(&self, grace: Duration) -> bool {
        drop(self.save_permit.lock().take());
        matches!(
            self.saves_done.recv_timeout(grace),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected)
        )
    }

    // Managed instances start schedulers only after the manager commits
    // candidate health. Repeated activation is safe after a lost ack.
    pub(super) fn activate(&self, shutdown: Arc<std::sync::atomic::AtomicBool>, quota: bool) {
        self.started.call_once(|| {
            let hub = self.hub.clone();
            self.backend.start_background_tasks(
                Arc::new(move |provider| hub.quota_updated(provider)),
                shutdown,
                quota,
            );
        });
    }

    // Reuse the listener's clock and an idle worker. A sweep is counted
    // during maintenance, and cannot keep an idle daemon or worker alive.
    pub(super) fn schedule_asset_sweep(&self) -> bool {
        if !self.started.is_completed() {
            return false;
        }
        let admission = self.admission.lock();
        if admission.closed {
            return false;
        }
        let mut state = self.background.queue.state.lock();
        if !state.sweeping {
            state.sweeping = true;
            state.sweep = Some(Arc::downgrade(&self.backend));
            state.jobs += 1;
            self.background.queue.wake.notify_one();
        }
        true
    }

    pub(super) fn subscribe(
        &self,
        cursors: &[super::ReplayCursor],
        messages: Outbox,
        resync: bool,
    ) -> anyhow::Result<(u64, VecDeque<super::QueuedFrame>)> {
        let admission = self.admission.lock();
        anyhow::ensure!(!admission.closed, "service is in maintenance");
        Ok(self.hub.subscribe_with_recovery(cursors, messages, resync))
    }

    pub(super) fn transfer(&self) -> Result<Transfer<'_>, &'static str> {
        let mut admission = self.admission.lock();
        if admission.closed {
            return Err("service is in maintenance");
        }
        // These sockets already count towards MAX_CONNECTIONS. Limit their
        // share so ordinary traffic and the supervisor can still connect.
        if admission.transfers >= super::MAX_CONNECTIONS / 4 {
            return Err(OVERLOADED);
        }
        admission.transfers += 1;
        Ok(Transfer(&self.admission))
    }

    // The same guard covers subscription, enqueue, and the final idle check.
    // Workers keep their byte/count reservation through the completed reply.
    pub(super) fn maintenance(&self, action: &str) -> anyhow::Result<Vec<String>> {
        self.maintenance_with_confirmation(action, &[])
    }

    /// Only a desktop supervising this child may confirm a destructive quit.
    /// A confirmation cannot admit a different set of blockers observed after
    /// the prompt opened. Compare and close admission under the same lock.
    pub(super) fn maintenance_with_confirmation(
        &self,
        action: &str,
        confirmed: &[String],
    ) -> anyhow::Result<Vec<String>> {
        let mut admission = self.admission.lock();
        if action == "resume" {
            admission.closed = false;
            return Ok(Vec::new());
        }
        anyhow::ensure!(
            matches!(action, "inspect" | "drain"),
            "invalid maintenance operation"
        );
        let mut result = Vec::new();
        let jobs: usize = [
            &self.quick,
            &self.persistence,
            &self.drafts,
            &self.background,
            &self.runtime,
        ]
        .iter()
        .map(|p| p.queue.state.lock().jobs)
        .sum();
        if jobs > 0 {
            result.push(format!("pendingRequest:{jobs}"));
        }
        // Legacy clients cannot confirm a durable resync. New clients may
        // reconnect across a planned stop once all accepted work has drained.
        let clients = self
            .hub
            .state
            .lock()
            .subscribers
            .values()
            .filter(|s| !s.resumable || s.bytes.load(std::sync::atomic::Ordering::Acquire) > 0)
            .count()
            + admission.transfers;
        if clients > 0 {
            result.push(format!("connectedClient:{clients}"));
        }
        // Never wait for a backend lock held by an in-flight RPC.
        if jobs == 0 {
            for (kind, count) in self.backend.maintenance_blockers() {
                if count > 0 {
                    result.push(format!("{kind}:{count}"));
                }
            }
        }
        if action == "drain" && (result.is_empty() || result == confirmed) {
            admission.closed = true;
            result.clear();
        }
        Ok(result)
    }

    /// A rejected notification has no request id to reply to. Its caller
    /// must send an explicit rejection and close the connection.
    pub(super) fn dispatch(
        &self,
        request: Request,
        outgoing: Outbox,
        source_subscriber_id: u64,
        bytes: usize,
    ) -> Result<(), &'static str> {
        // Resolving a provider identity can read executable and account
        // metadata. Keep it outside the admission lock shared by all RPCs.
        let discovery_key = Key::for_command(&request.command);
        let admission = self.admission.lock();
        if self.hub.shutdown.load(Ordering::Acquire) {
            return Err("service is shutting down");
        }
        if admission.closed {
            return Err("service is in maintenance");
        }
        let serial = command_targets_runtime(&request.command).then_some(request.session_id);
        let (pool, save) = match request.command {
            Command::SaveTaskState { .. } => (&self.persistence, true),
            // Draft writes have their own ordering and must keep progressing
            // while a task save is waiting for its session.
            Command::SaveComposerDrafts { .. }
            | Command::ApplyComposerDraftChanges { .. }
            | Command::CompareComposerDraftChanges { .. } => (&self.drafts, true),
            Command::RemoveSession => (&self.runtime, true),
            Command::UpdateSettings { .. } | Command::PatchSettings { .. } => {
                (&self.background, true)
            }
            _ if serial.is_some() => (&self.runtime, false),
            // A stuck installer can occupy every background worker.
            Command::CancelProviderUpdate { .. }
            | Command::GetSettings
            | Command::HydrateSession { .. }
            | Command::ListSubagents { .. }
            | Command::ReadToolOutput { .. }
            | Command::ReadSubagentOutput { .. }
            | Command::LoadTaskState
            | Command::LoadComposerDrafts => (&self.quick, false),
            _ => (&self.background, false),
        };
        let save_permit = if save {
            Some(
                self.save_permit
                    .lock()
                    .clone()
                    .ok_or("service is shutting down")?,
            )
        } else {
            None
        };
        let scan = match &request.command {
            Command::Workspace {
                operation: WorkspaceOperation::AwaitMutation { request_id },
            } => Some(SharedJob::Mutation(*request_id)),
            Command::Workspace { operation }
                if operation.is_mutation() && !request.request_id.is_nil() =>
            {
                Some(SharedJob::Mutation(request.request_id))
            }
            _ => discovery_key.map(|key| {
                SharedJob::Discovery(self.hub.discovery_generation.load(Ordering::Acquire), key)
            }),
        };
        let job = Box::new(Job {
            _save_permit: save_permit,
            queued: Instant::now(),
            scan,
            request,
            outgoing,
            source_subscriber_id,
            bytes,
            serial,
            backend: self.backend.clone(),
            hub: self.hub.clone(),
        });
        if let Err(job) = pool.submit(job) {
            let request = &job.request;
            let mut event = job.outgoing.request_diagnostic(request)("rpc.overloaded");
            event.source = Some(pool.name);
            event.output_bytes = Some(bytes as u64);
            event.warn();
            if request.request_id.is_nil() {
                return Err(OVERLOADED);
            }
            // A completed mutation may be retried after a disconnect. Return
            // its original receipt, but do not cache a transient refusal.
            let outcome = if super::durable_operation(&request.command)
                || super::terminal_command(&request.command)
                || matches!(request.command, Command::AttachSession)
            {
                failure(OVERLOADED)
            } else {
                self.hub
                    .cached_response(super::response_key(request))
                    .unwrap_or_else(|| failure(OVERLOADED))
            };
            enqueue_response(&job.outgoing, request.request_id, outcome);
        }
        Ok(())
    }
}

fn failure(message: &str) -> ResponseOutcome {
    ResponseOutcome::Error {
        error: RpcError {
            message: message.into(),
        },
    }
}

#[derive(Clone, Hash, PartialEq, Eq)]
enum SharedJob {
    Discovery(usize, Key),
    Mutation(Uuid),
}

struct Follower {
    id: Uuid,
    outgoing: Outbox,
    bytes: usize,
}

struct Job {
    _save_permit: Option<crossbeam_channel::Sender<()>>,
    queued: Instant,
    scan: Option<SharedJob>,
    request: Request,
    outgoing: Outbox,
    source_subscriber_id: u64,
    bytes: usize,
    serial: Option<Uuid>,
    backend: Arc<dyn Backend>,
    hub: Arc<Hub>,
}

impl Job {
    fn run(self, now: Instant) -> ResponseOutcome {
        let diagnostic = self.outgoing.request_diagnostic(&self.request);
        let wait = now.saturating_duration_since(self.queued);
        if let Command::Workspace {
            operation: WorkspaceOperation::AwaitMutation { request_id },
        } = &self.request.command
        {
            // A running operation takes this query as a follower. A finished
            // one can be retrieved until its bounded receipt is evicted.
            let key = (
                *request_id,
                Some(std::mem::discriminant(&self.request.command)),
            );
            return self.hub.cached_response(key).unwrap_or_else(|| {
                diagnostic("rpc.receipt_missing").warn();
                failure("No receipt available. Check the workspace before retrying.")
            });
        }
        let notification = self.request.request_id.is_nil();
        let outgoing = self.outgoing.clone();
        let invalidates = discovery::invalidates(&self.request.command);
        if matches!(&self.request.command, Command::Workspace { .. })
            && (wait >= WORKSPACE_QUEUE_LIMIT || (invalidates && outgoing.messages.is_closed()))
        {
            // A replay after a disconnection can still retrieve an earlier
            // receipt. A queued mutation that never ran must not start now.
            let key = super::response_key(&self.request);
            if let Some(receipt) = self.hub.cached_response(key) {
                return receipt;
            }
            let mut event = diagnostic("rpc.expired");
            event.wait_ms = Some(wait.as_millis() as u64);
            event.cause = Some(if wait >= WORKSPACE_QUEUE_LIMIT {
                "timeout"
            } else {
                "disconnected"
            });
            event.error();
            let expired = failure("workspace request expired before execution");
            if invalidates && !notification {
                self.hub.cache_response(key, &expired);
            }
            return expired;
        }
        let hub = self.hub.clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            process_request(
                self.request,
                self.outgoing,
                self.source_subscriber_id,
                self.backend,
                self.hub,
                wait,
            )
            .1
        }));
        // Advance before publishing the acknowledgement. Subscribers already
        // attached to an older scan still receive that scan's result.
        if invalidates {
            hub.discovery_generation.fetch_add(1, Ordering::Release);
        }
        result.unwrap_or_else(|_| {
            diagnostic("rpc.worker_panicked").error();
            if notification {
                outgoing.messages.close();
            }
            failure("daemon request worker failed")
        })
    }
}

struct Pool {
    name: &'static str,
    queue: Arc<Queue>,
    max_jobs: usize,
    max_bytes: usize,
}

#[derive(Default)]
struct Queue {
    state: Mutex<State>,
    wake: Condvar,
}

#[derive(Default)]
struct State {
    sweep: Option<std::sync::Weak<dyn Backend>>,
    sweeping: bool,
    ready: VecDeque<Box<Job>>,
    // A duplicate still pays its entire admission charge, but waits here
    // without borrowing a worker or retaining another backend.
    scans: HashMap<SharedJob, Vec<Follower>>,
    // A registered session has exactly one job running or on the ready
    // queue. Its remaining jobs cannot run until that job completes.
    waiting: HashMap<Uuid, VecDeque<Box<Job>>>,
    jobs: usize,
    bytes: usize,
    stopping: bool,
}

impl Pool {
    fn new(
        name: &'static str,
        workers: usize,
        max_jobs: usize,
        max_bytes: usize,
    ) -> io::Result<Self> {
        let pool = Self {
            name,
            queue: Arc::default(),
            max_jobs,
            max_bytes,
        };
        for index in 0..workers {
            let queue = pool.queue.clone();
            std::thread::Builder::new()
                .name(format!("launcher-daemon-{name}-{index}"))
                .spawn(move || queue.run())?;
        }
        Ok(pool)
    }

    fn submit(&self, mut job: Box<Job>) -> Result<(), Box<Job>> {
        // Keep room for controls without letting them jump earlier commands
        // in the same session, especially a start or generation change.
        let control = matches!(
            job.request.command,
            Command::Cancel
                | Command::CancelTurn { .. }
                | Command::StopComputerUse { .. }
                | Command::CancelComputerUse
                | Command::CloseSession
                | Command::CloseTerminal
                | Command::DetachTerminal
                | Command::Respond { .. }
                | Command::RespondUserInput { .. }
                | Command::RejectComputerTool { .. }
                | Command::StopBackgroundWork { .. }
        );
        let (extra_jobs, extra_bytes, extra_session) =
            if control { (32, 2 * MIB, 4) } else { (0, 0, 0) };
        let mut state = self.queue.state.lock();
        // Consecutive size notifications can collapse. Never cross input,
        // an acknowledged command, a runtime change or a writer handoff.
        if job.request.request_id.is_nil()
            && matches!(job.request.command, Command::ResizeTerminal { .. })
            && let Some(id) = job.serial
            && let Some(last) = state.waiting.get(&id).and_then(|q| q.back())
            && last.request.request_id.is_nil()
            && matches!(last.request.command, Command::ResizeTerminal { .. })
            && last.source_subscriber_id == job.source_subscriber_id
            && last.request.runtime_id == job.request.runtime_id
        {
            let remaining = state.bytes - last.bytes;
            if job.bytes <= self.max_bytes.saturating_sub(remaining) {
                state.bytes = remaining + job.bytes;
                *state.waiting.get_mut(&id).unwrap().back_mut().unwrap() = job;
                return Ok(());
            }
        }
        if state.jobs >= self.max_jobs + extra_jobs
            || job.bytes > (self.max_bytes + extra_bytes).saturating_sub(state.bytes)
            || job
                .serial
                .and_then(|id| state.waiting.get(&id))
                .is_some_and(|waiting| waiting.len() >= MAX_SESSION_WAITING + extra_session)
        {
            return Err(job);
        }
        state.jobs += 1;
        state.bytes += job.bytes;
        if let Some(scan) = &job.scan {
            use std::collections::hash_map::Entry;
            match state.scans.entry(scan.clone()) {
                Entry::Occupied(mut entry) => {
                    entry.get_mut().push(Follower {
                        id: job.request.request_id,
                        outgoing: job.outgoing,
                        bytes: job.bytes,
                    });
                    return Ok(());
                }
                Entry::Vacant(entry) => {
                    if matches!(
                        job.request.command,
                        Command::Workspace {
                            operation: WorkspaceOperation::AwaitMutation { .. }
                        }
                    ) {
                        // A lookup is never a leader for a future write.
                        job.scan = None;
                    } else {
                        entry.insert(Vec::new());
                    }
                }
            }
        }
        if let Some(id) = job.serial {
            if let Some(waiting) = state.waiting.get_mut(&id) {
                waiting.push_back(job);
                return Ok(());
            }
            state.waiting.insert(id, VecDeque::new());
        }
        state.ready.push_back(job);
        self.queue.wake.notify_one();
        Ok(())
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.queue.state.lock().stopping = true;
        self.queue.wake.notify_all();
    }
}

impl Queue {
    fn run(&self) {
        loop {
            let job = {
                let mut state = self.state.lock();
                loop {
                    if let Some(job) = state.ready.pop_front() {
                        break job;
                    }
                    if state.stopping {
                        return;
                    }
                    if let Some(backend) = state.sweep.take() {
                        drop(state);
                        if let Some(backend) = backend.upgrade() {
                            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                backend.sweep_assets()
                            }));
                        }
                        state = self.state.lock();
                        state.sweeping = false;
                        state.jobs -= 1;
                        continue;
                    }
                    self.wake.wait(&mut state);
                }
            };
            let serial = job.serial;
            let mut bytes = job.bytes;
            let id = job.request.request_id;
            let outgoing = job.outgoing.clone();
            let scan = job.scan.clone();
            let result = job.run(Instant::now());
            let followers = scan
                .and_then(|key| self.state.lock().scans.remove(&key))
                .unwrap_or_default();
            let count = 1 + followers.len();
            for follower in followers {
                bytes += follower.bytes;
                if !follower.id.is_nil() && !follower.outgoing.messages.is_closed() {
                    enqueue_response(&follower.outgoing, follower.id, result.clone());
                }
            }
            if !id.is_nil() {
                enqueue_response(&outgoing, id, result);
            }
            let mut state = self.state.lock();
            state.jobs -= count;
            state.bytes -= bytes;
            if let Some(id) = serial {
                // Rotate hot sessions behind other ready sessions. Retirement
                // and enqueueing use the same lock to prevent a lost wakeup.
                if let Some(next) = state.waiting.get_mut(&id).and_then(VecDeque::pop_front) {
                    state.ready.push_back(next);
                    self.wake.notify_one();
                } else {
                    state.waiting.remove(&id);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::{EventSink, ResponsePayload};
    use std::sync::atomic::AtomicUsize;

    #[derive(Default)]
    struct Recorder(AtomicUsize);

    impl Backend for Recorder {
        fn handle(&self, _: Request, _: EventSink) -> anyhow::Result<ResponsePayload> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(ResponsePayload::Ack)
        }
    }

    #[test]
    fn a_slow_task_save_does_not_block_draft_writes() {
        struct Saving {
            started: crossbeam_channel::Sender<()>,
            release: crossbeam_channel::Receiver<()>,
            draft: crossbeam_channel::Sender<()>,
        }
        impl Backend for Saving {
            fn handle(&self, request: Request, _: EventSink) -> anyhow::Result<ResponsePayload> {
                match request.command {
                    Command::SaveTaskState { .. } => {
                        self.started.send(())?;
                        self.release.recv_timeout(Duration::from_secs(10))?;
                    }
                    Command::ApplyComposerDraftChanges { .. } => self.draft.send(())?,
                    _ => unreachable!(),
                }
                Ok(ResponsePayload::Ack)
            }
        }
        let (started, saving) = crossbeam_channel::bounded(1);
        let (resume, release) = crossbeam_channel::bounded(1);
        let (draft, saved) = crossbeam_channel::bounded(1);
        let dispatcher = RequestDispatcher::new(
            Arc::new(Saving {
                started,
                release,
                draft,
            }),
            Arc::default(),
        )
        .unwrap();
        let (outgoing, _responses) = Outbox::bounded(4);
        let dispatch = |command| {
            dispatcher
                .dispatch(
                    Request {
                        request_id: Uuid::new_v4(),
                        session_id: Uuid::nil(),
                        runtime_id: Uuid::nil(),
                        command,
                    },
                    outgoing.clone(),
                    0,
                    128,
                )
                .unwrap();
        };
        dispatch(Command::SaveTaskState {
            compact_ack: Some(true),
            projects: vec![],
            sessions: vec![],
            live_session_ids: vec![],
        });
        saving.recv_timeout(Duration::from_secs(2)).unwrap();
        dispatch(Command::ApplyComposerDraftChanges { changes: vec![] });
        let result = saved.recv_timeout(Duration::from_secs(2));
        assert!(!dispatcher.finish_saves(Duration::ZERO));
        resume.send(()).unwrap();
        result.expect("draft write queued behind a slow task save");
        assert!(dispatcher.finish_saves(Duration::from_secs(2)));
    }

    #[test]
    fn shutdown_waits_for_queued_drafts_after_disconnect_but_not_a_stalled_read() {
        struct Held(crossbeam_channel::Sender<(Uuid, crossbeam_channel::Sender<()>)>);

        impl Backend for Held {
            fn handle(&self, request: Request, _: EventSink) -> anyhow::Result<ResponsePayload> {
                let (release, wait) = crossbeam_channel::bounded(1);
                self.0.send((request.request_id, release))?;
                wait.recv_timeout(Duration::from_secs(10))?;
                Ok(ResponsePayload::Ack)
            }
        }

        let (started, events) = crossbeam_channel::unbounded();
        let dispatcher = RequestDispatcher::new(Arc::new(Held(started)), Arc::default()).unwrap();
        let (outgoing, replies) = Outbox::bounded(4);
        let dispatch = |command| {
            let request_id = Uuid::new_v4();
            dispatcher.dispatch(
                Request {
                    request_id,
                    session_id: Uuid::nil(),
                    runtime_id: Uuid::nil(),
                    command,
                },
                outgoing.clone(),
                0,
                128,
            )?;
            Ok::<_, &'static str>(request_id)
        };
        let started = |expected| {
            let (id, release) = events.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(id, expected);
            release
        };
        let read = started(dispatch(Command::LoadComposerDrafts).unwrap());
        let first =
            started(dispatch(Command::ApplyComposerDraftChanges { changes: vec![] }).unwrap());
        let second_id = dispatch(Command::CompareComposerDraftChanges { changes: vec![] }).unwrap();
        drop(replies);

        // Seal admission with a zero budget. The second write still counts
        // before it starts, even though no connection can receive its ACK.
        assert!(!dispatcher.finish_saves(Duration::ZERO));
        assert!(dispatch(Command::ApplyComposerDraftChanges { changes: vec![] }).is_err());
        first.send(()).unwrap();
        let second = started(second_id);
        assert!(!dispatcher.finish_saves(Duration::ZERO));
        second.send(()).unwrap();
        assert!(dispatcher.finish_saves(Duration::from_secs(2)));
        read.send(()).unwrap();
    }

    #[test]
    fn expired_or_disconnected_queued_checkout_never_reaches_the_backend() {
        let backend = Arc::new(Recorder::default());
        let (outgoing, _replies) = Outbox::bounded(4);
        let queued = Instant::now();
        let deadline = queued + WORKSPACE_QUEUE_LIMIT;
        let job = || Job {
            _save_permit: None,
            queued,
            scan: None,
            request: Request {
                request_id: Uuid::new_v4(),
                session_id: Uuid::nil(),
                runtime_id: Uuid::nil(),
                command: Command::Workspace {
                    operation: WorkspaceOperation::CheckoutBranch {
                        cwd: "test".into(),
                        repository: None,
                        branch: "late".into(),
                        create: true,
                    },
                },
            },
            outgoing: outgoing.clone(),
            source_subscriber_id: 0,
            bytes: 128,
            serial: None,
            backend: backend.clone(),
            hub: Arc::default(),
        };
        assert!(matches!(job().run(deadline), ResponseOutcome::Error { .. }));
        assert!(matches!(
            job().run(deadline - Duration::from_millis(1)),
            ResponseOutcome::Ok { .. }
        ));
        outgoing.messages.close();
        assert!(matches!(job().run(queued), ResponseOutcome::Error { .. }));
        assert_eq!(backend.0.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn queued_sizes_collapse_only_between_input_and_acknowledgement_boundaries() {
        // No worker: the first job owns the runtime until we inspect the queue.
        let pool = Pool::new("test", 0, 128, MIB).unwrap();
        let (outgoing, _replies) = Outbox::bounded(4);
        let id = Uuid::new_v4();
        let runtime_id = Uuid::new_v4();
        let send = |request_id, command, bytes| {
            assert!(
                pool.submit(Box::new(Job {
                    _save_permit: None,
                    queued: Instant::now(),
                    scan: None,
                    request: Request {
                        request_id,
                        session_id: id,
                        runtime_id,
                        command
                    },
                    outgoing: outgoing.clone(),
                    source_subscriber_id: 1,
                    bytes,
                    serial: Some(id),
                    backend: Arc::new(Recorder::default()),
                    hub: Arc::default(),
                }))
                .is_ok()
            );
        };
        let resize = |cols| Command::ResizeTerminal { cols, rows: 24 };
        let input = || Command::WriteTerminal { data: vec![42] };
        send(Uuid::nil(), input(), 32);
        for cols in 80..180 {
            send(Uuid::nil(), resize(cols), cols as usize);
        }
        send(Uuid::nil(), input(), 32);
        send(Uuid::nil(), resize(180), 180);
        send(Uuid::new_v4(), resize(181), 181);
        send(Uuid::nil(), resize(182), 182);
        let state = pool.queue.state.lock();
        assert_eq!(state.jobs, 6);
        assert_eq!(state.bytes, 32 + 179 + 32 + 180 + 181 + 182);
        let waiting = &state.waiting[&id];
        assert_eq!(waiting.len(), 5);
        assert!(matches!(
            waiting[0].request.command,
            Command::ResizeTerminal { cols: 179, .. }
        ));
        assert!(matches!(
            waiting[1].request.command,
            Command::WriteTerminal { .. }
        ));
        assert!(!waiting[3].request.request_id.is_nil());
    }
}
