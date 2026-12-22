//! Daemon-owned quota coordination: per-provider singleflight, short-lived
//! cache, live driver snapshot merging, and background staggered polling.
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::anyhow;
use crossbeam_channel::unbounded;
use launcher_protocol::model::ProviderKind;
use launcher_protocol::usage::PlanUsage;
use parking_lot::Mutex;
use uuid::Uuid;

use crate::quota_history::QuotaHistoryStore;
use crate::server::QuotaNotifier;
use crate::settings::DaemonSettingsStore;

/// Coalesce bursty multi-client opens (e.g. desktop + web opening the meter
/// within seconds) without serving stale numbers after a turn completes.
const CACHE_TTL_OK: Duration = Duration::from_secs(30);
const MAX_RETRY: Duration = Duration::from_secs(30 * 60);
const SCHEDULER_TICK: Duration = Duration::from_secs(1);
const SCHEDULER_RETRY_INTERVAL: Duration = Duration::from_secs(90);
const SCHEDULER_DISABLED_RECHECK: Duration = Duration::from_secs(30);
const SCHEDULER_UNINSTALLED_RECHECK: Duration = Duration::from_secs(60);
const SCHEDULER_INITIAL_DELAY: Duration = Duration::from_secs(4);
const SCHEDULER_STAGGER_STEP: Duration = Duration::from_secs(3);

enum NextPoll {
    At(Instant),
    // Manual retries and live driver events can change this deadline while
    // the scheduler sleeps. Read the latest cached outcome until recovery.
    Retry,
}

impl NextPoll {
    fn after(interval: Duration) -> Self {
        Self::At(Instant::now() + interval)
    }

    fn due(
        &mut self,
        coordinator: &QuotaCoordinator,
        provider: ProviderKind,
        now: Instant,
    ) -> bool {
        if let Self::At(deadline) = self {
            return now >= *deadline;
        }
        let revision = coordinator.settings.quota_revision(provider);
        let state = coordinator.provider_state(provider);
        let slot = state.slot.lock();
        let Some(last) = slot
            .last_settled
            .as_ref()
            .filter(|last| Some(last.revision.settings) == revision)
        else {
            // A settings change invalidated the failure. The caller rechecks
            // disabled providers before starting a worker.
            return true;
        };
        if last.failures > 0 {
            return now >= last.at + last.ttl();
        }
        let deadline = last.at + crate::usage::quota_poll_interval(provider);
        *self = Self::At(deadline);
        now >= deadline
    }
}

#[derive(Clone, Eq, PartialEq)]
struct QuotaRevision {
    settings: u64,
    key: String,
}

#[derive(Clone)]
struct SettledQuota {
    at: Instant,
    revision: QuotaRevision,
    fetch_id: Uuid,
    fetch_ms: u64,
    failures: u32,
    result: Result<Option<PlanUsage>, String>,
}

impl SettledQuota {
    fn ttl(&self) -> Duration {
        if self.failures == 0 {
            return CACHE_TTL_OK;
        }
        // Stable for every reader of this result. Never let the desktop's
        // periodic reads bypass the scheduler's retry deadline.
        let base = SCHEDULER_RETRY_INTERVAL * (1 << (self.failures - 1).min(5));
        let jitter = self.fetch_id.as_bytes()[0] as u32 % 11;
        (base + base * jitter / 100).min(MAX_RETRY)
    }

    fn read(
        &self,
        request: Option<Uuid>,
        provider: ProviderKind,
        source: &'static str,
        wait: Duration,
    ) -> anyhow::Result<Option<PlanUsage>> {
        if let Some(request) = request {
            let mut event = launcher_diagnostics::Event::new("quota.read");
            event.request = Some(request);
            event.provider = Some(provider.id());
            event.fetch_id = Some(self.fetch_id);
            event.source = Some(source);
            event.fetch_ms = Some(self.fetch_ms);
            event.wait_ms = Some(wait.as_millis() as u64);
            event.emit();
        }
        self.result.clone().map_err(|message| anyhow!(message))
    }
}

struct Probe {
    revision: QuotaRevision,
    result: OnceLock<SettledQuota>,
}

#[derive(Default)]
struct ProviderSlot {
    in_flight: Option<Arc<Probe>>,
    last_settled: Option<SettledQuota>,
}

#[derive(Default)]
struct ProviderQuotaState {
    slot: Mutex<ProviderSlot>,
    // Serialize publication to history and memory, never the upstream fetch.
    publish: Mutex<()>,
}

pub(crate) struct QuotaCoordinator {
    settings: Arc<DaemonSettingsStore>,
    history: Arc<QuotaHistoryStore>,
    notifier: Mutex<Option<QuotaNotifier>>,
    cli_versions: Mutex<HashMap<ProviderKind, String>>,
    providers: Mutex<HashMap<ProviderKind, Arc<ProviderQuotaState>>>,
}

impl QuotaCoordinator {
    pub fn new(settings: Arc<DaemonSettingsStore>, history: Arc<QuotaHistoryStore>) -> Self {
        Self {
            settings,
            history,
            notifier: Mutex::new(None),
            cli_versions: Mutex::new(HashMap::new()),
            providers: Mutex::new(HashMap::new()),
        }
    }

    pub fn set_notifier(&self, notifier: QuotaNotifier) {
        *self.notifier.lock() = Some(notifier);
    }

    pub fn remember_cli_version(&self, provider: ProviderKind, version: Option<&str>) {
        if let Some(version) = version.map(str::trim).filter(|v| !v.is_empty()) {
            self.cli_versions
                .lock()
                .insert(provider, version.to_owned());
        }
    }

    fn cached_cli_version(&self, provider: ProviderKind) -> Option<String> {
        self.cli_versions.lock().get(&provider).cloned()
    }

    fn provider_state(&self, provider: ProviderKind) -> Arc<ProviderQuotaState> {
        self.providers
            .lock()
            .entry(provider)
            .or_insert_with(|| Arc::new(ProviderQuotaState::default()))
            .clone()
    }

    fn revision(&self, provider: ProviderKind) -> Option<QuotaRevision> {
        let (settings, binary) = self.settings.quota_target(provider)?;
        let key = crate::provider_instance::quota_key(provider, binary.as_deref());
        Some(QuotaRevision { settings, key })
    }

    fn notify_updated(&self, provider: ProviderKind) {
        if let Some(notifier) = self.notifier.lock().clone() {
            notifier(provider);
        }
    }

    /// Fetch quota for `provider`, coalescing concurrent callers via
    /// singleflight and reusing very recent readings unless `force` is set.
    ///
    /// Always resolves the provider binary from daemon-owned settings rather
    /// than trusting a client-supplied path on the wire.
    pub fn fetch(
        &self,
        provider: ProviderKind,
        request: Option<Uuid>,
        cli_version: Option<&str>,
        force: bool,
    ) -> anyhow::Result<Option<PlanUsage>> {
        self.remember_cli_version(provider, cli_version);
        self.fetch_with(provider, request, force, || {
            let Some((_, binary)) = self.settings.quota_target(provider) else {
                return Ok(None);
            };
            let version = self.cached_cli_version(provider);
            crate::usage::fetch_provider_quota(provider, binary.as_deref(), version.as_deref())
        })
    }

    pub(crate) fn fetch_with<F>(
        &self,
        provider: ProviderKind,
        request: Option<Uuid>,
        force: bool,
        fetcher: F,
    ) -> anyhow::Result<Option<PlanUsage>>
    where
        F: FnOnce() -> anyhow::Result<Option<PlanUsage>>,
    {
        self.fetch_with_cache_clock(provider, request, force, Instant::now, fetcher)
    }

    fn fetch_with_cache_clock(
        &self,
        provider: ProviderKind,
        request: Option<Uuid>,
        force: bool,
        cache_now: impl FnOnce() -> Instant,
        fetcher: impl FnOnce() -> anyhow::Result<Option<PlanUsage>>,
    ) -> anyhow::Result<Option<PlanUsage>> {
        let Some(revision) = self.revision(provider) else {
            return Ok(None);
        };
        let state = self.provider_state(provider);
        let probe = {
            let mut slot = state.slot.lock();
            if let Some(probe) = &slot.in_flight
                && probe.revision == revision
            {
                Arc::clone(probe)
            } else {
                if !force
                    && let Some(settled) = &slot.last_settled
                    && settled.revision == revision
                    && cache_now().duration_since(settled.at) < settled.ttl()
                {
                    return settled.read(request, provider, "cache", Duration::ZERO);
                }
                let probe = Arc::new(Probe {
                    revision: revision.clone(),
                    result: OnceLock::new(),
                });
                slot.in_flight = Some(Arc::clone(&probe));
                probe
            }
        };

        // Waiters hold this exact probe, so a subsequent forced refresh
        // cannot replace their result or its diagnostic identity.
        let waiting = Instant::now();
        let mut direct = false;
        let mut notify = false;
        let settled = probe.result.get_or_init(|| {
            direct = true;
            let (settled, changed) = self.collect(provider, &state, revision.clone(), fetcher);
            notify = changed;
            settled
        });
        if direct {
            let mut slot = state.slot.lock();
            if slot
                .in_flight
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &probe))
            {
                slot.in_flight = None;
            }
            drop(slot);
            if notify {
                self.notify_updated(provider);
            }
        }
        if self.revision(provider).as_ref() != Some(&revision) {
            return Ok(None);
        }
        if direct {
            settled.read(request, provider, "direct", Duration::ZERO)
        } else {
            settled.read(request, provider, "joined", waiting.elapsed())
        }
    }

    fn collect(
        &self,
        provider: ProviderKind,
        state: &ProviderQuotaState,
        revision: QuotaRevision,
        fetcher: impl FnOnce() -> anyhow::Result<Option<PlanUsage>>,
    ) -> (SettledQuota, bool) {
        let started = Instant::now();
        let fetch_id = Uuid::new_v4();
        let result = fetcher();
        let fetch_ms = started.elapsed().as_millis() as u64;
        let failure = result.as_ref().err().map(|error| {
            let mut event = launcher_diagnostics::Event::new("quota.fetch_failed");
            event.provider = Some(provider.id());
            event.fetch_id = Some(fetch_id);
            event.elapsed_ms = Some(fetch_ms);
            crate::usage::describe_probe_failure(&mut event, error);
            event
        });
        let _publish = state.publish.lock();
        // A live driver reading received during a slow probe is newer.
        if let Some(live) = &state.slot.lock().last_settled
            && live.revision == revision
            && live.at >= started
        {
            return (live.clone(), false);
        }
        let still_valid = self.revision(provider).as_ref() == Some(&revision);
        let outcome = if still_valid {
            if let Err(error) = self
                .history
                .record(&revision.key, result.as_ref().ok().and_then(Option::as_ref))
            {
                launcher_diagnostics::failed("quota.save_failed", error.root_cause());
                eprintln!(
                    "launcher-daemon: failed to persist quota history for {}: {error:#}",
                    provider.id()
                );
            }
            result.map_err(|error| format!("{error:#}"))
        } else {
            Ok(None)
        };

        let mut slot = state.slot.lock();
        let was_empty = slot.last_settled.as_ref().is_some_and(|settled| {
            settled.revision == revision && matches!(settled.result, Ok(None))
        });
        let failures = if outcome.is_err() {
            slot.last_settled
                .as_ref()
                .filter(|last| last.revision == revision)
                .map_or(1, |last| last.failures.saturating_add(1))
        } else {
            0
        };
        let notify = still_valid && !(was_empty && matches!(outcome, Ok(None)));
        let settled = SettledQuota {
            at: Instant::now(),
            revision,
            fetch_id,
            fetch_ms,
            failures,
            result: outcome,
        };
        if still_valid {
            if let Some(mut event) = failure {
                event.count = Some(failures as usize);
                event.retry_ms = Some(settled.ttl().as_millis() as u64);
                event.warn();
            } else if let Some(previous) = &slot.last_settled
                && previous.revision == settled.revision
                && previous.failures > 0
            {
                let mut event = launcher_diagnostics::Event::new("quota.fetch_recovered");
                event.provider = Some(provider.id());
                event.fetch_id = Some(fetch_id);
                event.count = Some(previous.failures as usize);
                event.elapsed_ms = Some(fetch_ms);
                event.emit();
            }
            slot.last_settled = Some(settled.clone());
        }
        (settled, notify)
    }

    /// Merge and persist a live rate-limit snapshot pushed by an active driver
    /// (such as Codex's `account/rateLimits/updated` notification) so history
    /// and all connected clients stay consistent without dropping fields the
    /// live stream omits (such as banked resets or model-scoped windows).
    pub fn record_live_update(
        &self,
        provider: ProviderKind,
        incoming: PlanUsage,
        source: Option<&str>,
    ) -> Option<PlanUsage> {
        // A notification may still be in the mailbox after its runtime has
        // retired. Without its original instance we cannot assign ownership.
        let source = source?;
        let state = self.provider_state(provider);
        let publish = state.publish.lock();
        let revision = self.revision(provider)?;
        if revision.key != format!("{}:{source}", provider.id()) {
            return None;
        }
        let cached_previous = {
            let slot = state.slot.lock();
            slot.last_settled
                .as_ref()
                .filter(|settled| settled.revision == revision)
                .and_then(|settled| settled.result.as_ref().ok())
                .and_then(Option::as_ref)
                .cloned()
        };
        let previous =
            cached_previous.or_else(|| self.history.latest_usage(&revision.key).ok().flatten());
        let merged = merge_live_plan_usage(previous.as_ref(), incoming);

        if let Err(error) = self.history.record(&revision.key, Some(&merged)) {
            launcher_diagnostics::failed("quota.save_failed", error.root_cause());
            eprintln!(
                "launcher-daemon: failed to persist live quota update for {}: {error:#}",
                provider.id()
            );
        }
        // The database write can wait behind another history reader. A
        // settings change in that interval must not reach the new profile.
        if self.settings.quota_revision(provider) != Some(revision.settings) {
            return None;
        }
        {
            let mut slot = state.slot.lock();
            slot.last_settled = Some(SettledQuota {
                at: Instant::now(),
                revision,
                fetch_id: Uuid::new_v4(),
                fetch_ms: 0,
                failures: 0,
                result: Ok(Some(merged.clone())),
            });
        }
        drop(publish);
        self.notify_updated(provider);
        Some(merged)
    }

    /// Run the daemon-owned staggered background collector until `shutdown`.
    pub fn start_scheduler(self: Arc<Self>, shutdown: Arc<AtomicBool>) {
        if let Err(error) = std::thread::Builder::new()
            .name("launcher-daemon-quota-scheduler".into())
            .spawn(move || self.run_scheduler(shutdown))
        {
            launcher_diagnostics::failed("quota.scheduler_failed", &error);
        }
    }

    fn run_scheduler(self: Arc<Self>, shutdown: Arc<AtomicBool>) {
        const MAX_CONCURRENT_PROBES: usize = 4;
        let start = Instant::now();
        let mut next_due: HashMap<ProviderKind, NextPoll> = ProviderKind::ALL
            .into_iter()
            .enumerate()
            .map(|(index, provider)| {
                let offset = SCHEDULER_INITIAL_DELAY + SCHEDULER_STAGGER_STEP * index as u32;
                (provider, NextPoll::At(start + offset))
            })
            .collect();
        let mut in_flight: HashSet<ProviderKind> = HashSet::new();
        let (done_tx, done_rx) = unbounded::<(ProviderKind, NextPoll)>();

        while !shutdown.load(Ordering::Acquire) {
            while let Ok((provider, next)) = done_rx.try_recv() {
                in_flight.remove(&provider);
                next_due.insert(provider, next);
            }

            let now = Instant::now();
            let mut launched = false;
            if in_flight.len() < MAX_CONCURRENT_PROBES {
                for provider in ProviderKind::ALL {
                    if in_flight.len() >= MAX_CONCURRENT_PROBES {
                        break;
                    }
                    if in_flight.contains(&provider) {
                        continue;
                    }
                    if !next_due
                        .get_mut(&provider)
                        .is_some_and(|next| next.due(&self, provider, now))
                    {
                        continue;
                    }
                    if self.settings.quota_revision(provider).is_none() {
                        next_due.insert(provider, NextPoll::after(SCHEDULER_DISABLED_RECHECK));
                        continue;
                    }

                    in_flight.insert(provider);
                    launched = true;
                    let coordinator = Arc::clone(&self);
                    let worker_shutdown = Arc::clone(&shutdown);
                    let worker_tx = done_tx.clone();
                    let spawn_result = std::thread::Builder::new()
                        .name(format!("launcher-quota-{}", provider.id()))
                        .spawn(move || {
                            let Some((_, binary_override)) =
                                coordinator.settings.quota_target(provider)
                            else {
                                let _ = worker_tx
                                    .send((provider, NextPoll::after(SCHEDULER_DISABLED_RECHECK)));
                                return;
                            };
                            crate::command_env::ensure_shell_environment();
                            if crate::provider_instance::configured_executable(
                                provider,
                                binary_override.as_deref(),
                            )
                            .is_none()
                            {
                                let _ = worker_tx.send((
                                    provider,
                                    NextPoll::after(SCHEDULER_UNINSTALLED_RECHECK),
                                ));
                                return;
                            }
                            if worker_shutdown.load(Ordering::Acquire) {
                                let _ = worker_tx
                                    .send((provider, NextPoll::after(SCHEDULER_RETRY_INTERVAL)));
                                return;
                            }
                            let outcome = coordinator.fetch(provider, None, None, false);
                            let next = match outcome {
                                Ok(_) => {
                                    NextPoll::after(crate::usage::quota_poll_interval(provider))
                                }
                                Err(_) => NextPoll::Retry,
                            };
                            let _ = worker_tx.send((provider, next));
                        });
                    if let Err(error) = spawn_result {
                        let mut event = launcher_diagnostics::Event::new("quota.worker_failed");
                        event.provider = Some(provider.id());
                        event.describe_error(&error);
                        event.error();
                        in_flight.remove(&provider);
                        next_due.insert(provider, NextPoll::after(SCHEDULER_RETRY_INTERVAL));
                    }
                }
            }

            if !launched {
                match done_rx.recv_timeout(SCHEDULER_TICK) {
                    Ok((provider, next)) => {
                        in_flight.remove(&provider);
                        next_due.insert(provider, next);
                    }
                    Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                    Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                }
            }
        }
    }
}

pub(crate) fn merge_live_plan_usage(
    previous: Option<&PlanUsage>,
    incoming: PlanUsage,
) -> PlanUsage {
    let Some(previous) = previous else {
        return incoming;
    };
    let mut windows = incoming.windows;
    for old_window in &previous.windows {
        let old_key = if old_window.id.is_empty() {
            old_window.label.as_str()
        } else {
            old_window.id.as_str()
        };
        let exists = windows.iter().any(|w| {
            let key = if w.id.is_empty() {
                w.label.as_str()
            } else {
                w.id.as_str()
            };
            key == old_key
        });
        if !exists {
            windows.push(old_window.clone());
        }
    }
    PlanUsage {
        plan_label: incoming.plan_label.or_else(|| previous.plan_label.clone()),
        windows,
        balances: if incoming.balances.is_empty() {
            previous.balances.clone()
        } else {
            incoming.balances
        },
        banked_resets: if incoming.banked_resets.is_empty() {
            previous.banked_resets.clone()
        } else {
            incoming.banked_resets
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use launcher_protocol::usage::{
        BankedResets, PlanBalance, PlanWindow, PlanWindowLabel, PlanWindowPeriod,
    };
    use std::sync::atomic::AtomicUsize;

    fn make_coordinator(root: &std::path::Path) -> Arc<QuotaCoordinator> {
        let settings = Arc::new(DaemonSettingsStore::open(root.join("settings.json")).unwrap());
        let history = Arc::new(QuotaHistoryStore::for_state_path(&root.join("app.db")));
        Arc::new(QuotaCoordinator::new(settings, history))
    }

    #[test]
    fn instance_switch_isolates_quota_cache_live_pushes_and_same_minute_history() {
        let root = std::env::temp_dir().join(format!("launcher-quota-instance-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let coordinator = make_coordinator(&root);
        let provider = ProviderKind::Codex;
        let select = |name: &str| {
            let mut settings = coordinator.settings.get();
            settings
                .provider_binary_overrides
                .insert(provider, root.join(name).to_string_lossy().into_owned());
            coordinator.settings.replace(settings).unwrap();
            coordinator.revision(provider).unwrap().key
        };
        let plan = |name: &str| PlanUsage {
            plan_label: Some(name.into()),
            windows: vec![],
            balances: vec![PlanBalance::credits(5.)],
            banked_resets: vec![],
        };
        let first = select("first");
        let initial = plan("first");
        coordinator
            .fetch_with(provider, None, false, || Ok(Some(initial.clone())))
            .unwrap();
        // A probe begun on the first instance cannot overwrite the next one.
        let stale = coordinator
            .fetch_with(provider, None, true, || {
                select("second");
                Ok(Some(plan("stale")))
            })
            .unwrap();
        assert!(stale.is_none());
        let second = coordinator.revision(provider).unwrap().key;
        assert_ne!(first, second);
        assert!(coordinator.history.latest_usage(&second).unwrap().is_none());
        assert!(
            coordinator
                .record_live_update(provider, plan("unowned"), None)
                .is_none()
        );
        assert!(coordinator.history.latest_usage(&second).unwrap().is_none());
        assert!(
            coordinator
                .record_live_update(provider, plan("late"), first.split_once(':').map(|v| v.1))
                .is_none()
        );
        let fresh = plan("second");
        let fetched = coordinator
            .fetch_with(provider, None, false, || Ok(Some(fresh.clone())))
            .unwrap();
        assert_eq!(fetched, Some(fresh.clone()));
        assert_eq!(
            coordinator.history.latest_usage(&second).unwrap(),
            Some(fresh)
        );
        assert_eq!(
            coordinator.history.latest_usage(&first).unwrap(),
            Some(initial.clone())
        );
        let samples = coordinator
            .history
            .load(provider, &[], |_| first.clone())
            .unwrap()
            .0;
        assert_eq!(samples.last().unwrap().usage.as_ref(), Some(&initial));
        drop(coordinator);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn singleflight_coalesces_concurrent_probes_and_cache_reuses_fresh_reading() {
        let root = std::env::temp_dir().join(format!("launcher-sf-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let coordinator = make_coordinator(&root);
        let calls = Arc::new(AtomicUsize::new(0));
        let notified = Arc::new(AtomicUsize::new(0));
        let notified_clone = Arc::clone(&notified);
        coordinator.set_notifier(Arc::new(move |_| {
            notified_clone.fetch_add(1, Ordering::SeqCst);
        }));

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let coordinator = Arc::clone(&coordinator);
            let calls = Arc::clone(&calls);
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                coordinator
                    .fetch_with(ProviderKind::Codex, None, false, || {
                        calls.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(80));
                        Ok(Some(PlanUsage {
                            plan_label: Some("Plus".into()),
                            windows: vec![],
                            balances: vec![PlanBalance::credits(10.0)],
                            banked_resets: vec![],
                        }))
                    })
                    .unwrap()
            }));
        }
        let first = handles.remove(0).join().unwrap().unwrap();
        let second = handles.remove(0).join().unwrap().unwrap();
        assert_eq!(first, second);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(notified.load(Ordering::SeqCst), 1);

        // Cached reading serves subsequent non-forced calls without re-probing.
        let cached = coordinator
            .fetch_with(ProviderKind::Codex, None, false, || {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(None)
            })
            .unwrap()
            .unwrap();
        assert_eq!(cached, first);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // `force = true` bypasses the cache and triggers a fresh probe.
        let forced = coordinator
            .fetch_with(ProviderKind::Codex, None, true, || {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(Some(PlanUsage {
                    plan_label: Some("Pro".into()),
                    windows: vec![],
                    balances: vec![PlanBalance::credits(5.0)],
                    banked_resets: vec![],
                }))
            })
            .unwrap()
            .unwrap();
        assert_eq!(forced.plan_label.as_deref(), Some("Pro"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        drop(coordinator);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failures_back_off_per_provider_and_force_can_recover() {
        let root = std::env::temp_dir().join(format!("launcher-backoff-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let coordinator = make_coordinator(&root);
        let provider = ProviderKind::Grok;
        let state = coordinator.provider_state(provider);
        let mut prior = Duration::ZERO;
        let reading = PlanUsage {
            plan_label: Some("Pro".into()),
            windows: vec![],
            balances: vec![PlanBalance::credits(0.0)],
            banked_resets: vec![],
        };
        coordinator
            .fetch_with(provider, None, true, || Ok(Some(reading.clone())))
            .unwrap();
        // Check expiry by looking forward. A fresh Windows runner's monotonic
        // clock may not have 30 minutes of representable history.
        let mut expires = state.slot.lock().last_settled.as_ref().unwrap().at + CACHE_TTL_OK;
        let mut next = NextPoll::Retry;
        for failures in 1..=7 {
            assert!(
                coordinator
                    .fetch_with_cache_clock(
                        provider,
                        None,
                        false,
                        || expires,
                        || Err(anyhow!("timeout")),
                    )
                    .is_err()
            );
            let settled = state.slot.lock().last_settled.clone().unwrap();
            assert_eq!(settled.failures, failures);
            let ttl = settled.ttl();
            assert!(ttl > prior || ttl == MAX_RETRY);
            assert!(ttl <= MAX_RETRY);
            prior = ttl;
            expires = settled.at + ttl;
            assert!(!next.due(&coordinator, provider, expires - Duration::from_millis(1)));
            assert!(next.due(&coordinator, provider, expires));
            assert!(
                coordinator
                    .fetch_with_cache_clock(
                        provider,
                        None,
                        false,
                        || settled.at + (ttl - Duration::from_millis(1)),
                        || panic!("expected cached failure before expiry"),
                    )
                    .is_err()
            );
        }
        assert_eq!(prior, MAX_RETRY);
        coordinator
            .fetch_with(ProviderKind::Codex, None, false, || Ok(None))
            .unwrap();
        assert_eq!(
            coordinator
                .history
                .latest_usage(&coordinator.revision(provider).unwrap().key)
                .unwrap(),
            Some(reading.clone())
        );
        coordinator
            .fetch_with(provider, None, true, || Ok(Some(reading)))
            .unwrap();
        let recovered = state.slot.lock().last_settled.clone().unwrap();
        assert_eq!(recovered.ttl(), CACHE_TTL_OK);
        // A force refresh succeeded during the long backoff. The scheduler
        // must resume at the normal interval, without waiting 30 minutes or
        // treating expiration of the 30-second reader cache as a new poll.
        let normal = recovered.at + crate::usage::quota_poll_interval(provider);
        assert!(normal < expires);
        assert!(!next.due(&coordinator, provider, normal - Duration::from_millis(1)));
        assert!(next.due(&coordinator, provider, normal));
        drop(coordinator);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn slow_probe_cannot_replace_newer_live_quota() {
        let root = std::env::temp_dir().join(format!("launcher-live-race-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let coordinator = make_coordinator(&root);
        let provider = ProviderKind::Codex;
        let live = PlanUsage {
            plan_label: Some("live".into()),
            windows: vec![],
            balances: vec![PlanBalance::credits(5.0)],
            banked_resets: vec![],
        };
        let result = coordinator
            .fetch_with(provider, None, false, || {
                coordinator
                    .record_live_update(
                        provider,
                        live.clone(),
                        coordinator
                            .revision(provider)
                            .unwrap()
                            .key
                            .split_once(':')
                            .map(|v| v.1),
                    )
                    .unwrap();
                Err(anyhow!("late timeout"))
            })
            .unwrap();
        assert_eq!(result.as_ref(), Some(&live));
        assert_eq!(
            coordinator
                .history
                .latest_usage(&coordinator.revision(provider).unwrap().key)
                .unwrap(),
            result
        );
        drop(coordinator);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn live_update_merges_banked_resets_and_persists_to_history() {
        let root = std::env::temp_dir().join(format!("launcher-live-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let coordinator = make_coordinator(&root);
        let initial = PlanUsage {
            plan_label: Some("Pro".into()),
            windows: vec![
                PlanWindow::with_label_kind(
                    PlanWindow::codex_id("primary_window", Some(300), None),
                    PlanWindowLabel::Period {
                        period: PlanWindowPeriod::Hours { count: 5 },
                        scope: None,
                        prefix: None,
                    },
                    10.0,
                    None,
                ),
                PlanWindow::with_label_kind(
                    PlanWindow::codex_id("secondary_window", Some(10080), Some("Code review")),
                    PlanWindowLabel::Period {
                        period: PlanWindowPeriod::Weekly,
                        scope: Some("Code review".into()),
                        prefix: None,
                    },
                    25.0,
                    None,
                ),
            ],
            balances: vec![PlanBalance::credits(12.0)],
            banked_resets: vec![BankedResets {
                source: "Codex".into(),
                count: 2,
                usable_now: Some(1),
                grants: vec![],
            }],
        };
        coordinator
            .fetch_with(ProviderKind::Codex, None, true, || Ok(Some(initial)))
            .unwrap();

        let partial = PlanUsage {
            plan_label: Some("Pro".into()),
            windows: vec![PlanWindow::with_label_kind(
                PlanWindow::codex_id("primary_window", Some(300), None),
                PlanWindowLabel::Period {
                    period: PlanWindowPeriod::Hours { count: 5 },
                    scope: None,
                    prefix: None,
                },
                35.0,
                None,
            )],
            balances: vec![],
            banked_resets: vec![],
        };
        let merged = coordinator
            .record_live_update(
                ProviderKind::Codex,
                partial,
                coordinator
                    .revision(ProviderKind::Codex)
                    .unwrap()
                    .key
                    .split_once(':')
                    .map(|v| v.1),
            )
            .unwrap();
        assert_eq!(merged.windows.len(), 2);
        assert_eq!(merged.windows[0].percent, 35.0);
        assert_eq!(merged.windows[1].percent, 25.0);
        assert_eq!(merged.balances, [PlanBalance::credits(12.0)]);
        assert_eq!(merged.banked_resets.len(), 1);
        assert_eq!(merged.banked_resets[0].count, 2);

        let (samples, providers) = coordinator
            .history
            .load(ProviderKind::Codex, &[], |p| {
                coordinator.revision(p).unwrap().key
            })
            .unwrap();
        assert_eq!(providers, [ProviderKind::Codex]);
        assert_eq!(samples.last().unwrap().usage.as_ref(), Some(&merged));
        drop(coordinator);
        std::fs::remove_dir_all(root).unwrap();
    }
}
