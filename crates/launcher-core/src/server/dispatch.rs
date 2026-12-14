//! Fixed worker pools. Each queued request owns its backend reference until
//! completion. Sleeping workers own only queue state, including during shutdown.

use super::{
    Backend, Command, Hub, Outbox, Request, ResponseOutcome, RpcError, command_targets_runtime,
    enqueue_response, handle_request,
};
use parking_lot::{Condvar, Mutex};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::Arc;
use uuid::Uuid;

const MIB: usize = 1024 * 1024;
pub(super) const BACKGROUND_WORKERS: usize = 3;
pub(super) const MAX_SESSION_WAITING: usize = 64;
const OVERLOADED: &str = "daemon request queue is full; retry later";

pub(super) struct RequestDispatcher {
    backend: Arc<dyn Backend>,
    hub: Arc<Hub>,
    admission: Mutex<Admission>,
    started: std::sync::Once,
    quick: Pool,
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
        Ok(Self {
            backend,
            hub,
            admission: Mutex::default(),
            started: std::sync::Once::new(),
            quick: Pool::new("quick", 2, 128, 8 * MIB)?,
            background: Pool::new("background", BACKGROUND_WORKERS, 64, 64 * MIB)?,
            runtime: Pool::new("runtime", 4, 256, 64 * MIB)?,
        })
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
        let jobs: usize = [&self.quick, &self.background, &self.runtime]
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
        if result.is_empty() && action == "drain" {
            admission.closed = true;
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
        let admission = self.admission.lock();
        if admission.closed {
            return Err("service is in maintenance");
        }
        let serial = command_targets_runtime(&request.command).then_some(request.session_id);
        let pool = if serial.is_some() {
            &self.runtime
        } else if matches!(
            request.command,
            // A stuck installer can occupy every background worker.
            Command::CancelProviderUpdate { .. }
                | Command::GetSettings
                | Command::HydrateSession { .. }
                | Command::LoadTaskState
                | Command::LoadComposerDrafts
        ) {
            &self.quick
        } else {
            &self.background
        };
        let job = Box::new(Job {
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
            let mut diagnostic = launcher_diagnostics::Event::scoped(
                "rpc.overloaded",
                request.session_id,
                request.runtime_id,
            );
            diagnostic.operation = Some(request.command.operation_name());
            diagnostic.emit();
            if request.request_id.is_nil() {
                return Err(OVERLOADED);
            }
            // A completed mutation may be retried after a disconnect. Return
            // its original receipt, but do not cache a transient refusal.
            let outcome = if super::durable_operation(&request.command)
                || super::terminal_command(&request.command)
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

struct Job {
    request: Request,
    outgoing: Outbox,
    source_subscriber_id: u64,
    bytes: usize,
    serial: Option<Uuid>,
    backend: Arc<dyn Backend>,
    hub: Arc<Hub>,
}

impl Job {
    fn run(self) {
        let request_id = self.request.request_id;
        let outgoing = self.outgoing.clone();
        // One backend panic must not strand the rest of this session or
        // permanently reduce the pool's capacity.
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            handle_request(
                self.request,
                self.outgoing,
                self.source_subscriber_id,
                self.backend,
                self.hub,
            );
        }))
        .is_err()
        {
            launcher_diagnostics::Event::new("rpc.worker_panicked").emit();
            if request_id.is_nil() {
                outgoing.messages.close();
            } else {
                enqueue_response(
                    &outgoing,
                    request_id,
                    failure("daemon request worker failed"),
                );
            }
        }
    }
}

struct Pool {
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
    ready: VecDeque<Box<Job>>,
    // A registered session has exactly one job running or on the ready
    // queue. Its remaining jobs cannot run until that job completes.
    waiting: HashMap<Uuid, VecDeque<Box<Job>>>,
    jobs: usize,
    bytes: usize,
    stopping: bool,
}

impl Pool {
    fn new(name: &str, workers: usize, max_jobs: usize, max_bytes: usize) -> io::Result<Self> {
        let pool = Self {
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

    fn submit(&self, job: Box<Job>) -> Result<(), Box<Job>> {
        // Keep room for controls without letting them jump earlier commands
        // in the same session, especially a start or generation change.
        let control = matches!(
            job.request.command,
            Command::Cancel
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
                    self.wake.wait(&mut state);
                }
            };
            let serial = job.serial;
            let bytes = job.bytes;
            job.run();
            let mut state = self.state.lock();
            state.jobs -= 1;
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
