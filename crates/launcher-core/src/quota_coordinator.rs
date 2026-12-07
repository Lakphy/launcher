//! Daemon-owned quota coordination: per-provider singleflight, short-lived
//! cache, live driver snapshot merging, and background staggered polling.
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::anyhow;
use crossbeam_channel::unbounded;
use launcher_protocol::model::ProviderKind;
use launcher_protocol::usage::PlanUsage;
use parking_lot::{Condvar, Mutex};

use crate::quota_history::QuotaHistoryStore;
use crate::server::QuotaNotifier;
use crate::settings::DaemonSettingsStore;

/// Coalesce bursty multi-client opens (e.g. desktop + web opening the meter
/// within seconds) without serving stale numbers after a turn completes.
const CACHE_TTL_OK: Duration = Duration::from_secs(30);
const CACHE_TTL_ERR: Duration = Duration::from_secs(15);
const SCHEDULER_TICK: Duration = Duration::from_secs(1);
const SCHEDULER_RETRY_INTERVAL: Duration = Duration::from_secs(90);
const SCHEDULER_DISABLED_RECHECK: Duration = Duration::from_secs(30);
const SCHEDULER_UNINSTALLED_RECHECK: Duration = Duration::from_secs(60);
const SCHEDULER_INITIAL_DELAY: Duration = Duration::from_secs(4);
const SCHEDULER_STAGGER_STEP: Duration = Duration::from_secs(3);

#[derive(Clone)]
struct SettledQuota {
    at: Instant,
    revision: u64,
    result: Result<Option<PlanUsage>, String>,
}

#[derive(Default)]
struct ProviderSlot {
    in_flight: bool,
    in_flight_generation: u64,
    last_settled: Option<SettledQuota>,
    last_waiter_result: Option<(u64, Result<Option<PlanUsage>, String>)>,
}

#[derive(Default)]
struct ProviderQuotaState {
    slot: Mutex<ProviderSlot>,
    done: Condvar,
}

struct InFlightGuard<'a> {
    state: &'a ProviderQuotaState,
    generation: u64,
    finished: bool,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let mut slot = self.state.slot.lock();
            slot.in_flight = false;
            slot.last_waiter_result = Some((
                self.generation,
                Err("quota probe aborted unexpectedly".into()),
            ));
            self.state.done.notify_all();
        }
    }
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
        _binary_override: Option<&str>,
        cli_version: Option<&str>,
        force: bool,
    ) -> anyhow::Result<Option<PlanUsage>> {
        self.remember_cli_version(provider, cli_version);
        let settings_doc = self.settings.get();
        let resolved_override = settings_doc
            .provider_binary_overrides
            .get(&provider)
            .cloned();
        let resolved_version = cli_version
            .map(str::to_owned)
            .or_else(|| self.cached_cli_version(provider));
        self.fetch_with(provider, force, move || {
            crate::usage::fetch_provider_quota(
                provider,
                resolved_override.as_deref(),
                resolved_version.as_deref(),
            )
        })
    }

    pub(crate) fn fetch_with<F>(
        &self,
        provider: ProviderKind,
        force: bool,
        fetcher: F,
    ) -> anyhow::Result<Option<PlanUsage>>
    where
        F: FnOnce() -> anyhow::Result<Option<PlanUsage>>,
    {
        let Some(revision) = self.settings.quota_revision(provider) else {
            return Ok(None);
        };
        let state = self.provider_state(provider);
        let generation = {
            let mut slot = state.slot.lock();
            if !force
                && let Some(settled) = &slot.last_settled
                && settled.revision == revision
            {
                let ttl = if settled.result.is_ok() {
                    CACHE_TTL_OK
                } else {
                    CACHE_TTL_ERR
                };
                if settled.at.elapsed() < ttl {
                    return settled
                        .result
                        .clone()
                        .map_err(|message| anyhow!(message));
                }
            }
            if slot.in_flight {
                let target_gen = slot.in_flight_generation;
                while slot.in_flight && slot.in_flight_generation == target_gen {
                    state.done.wait(&mut slot);
                }
                if self.settings.quota_revision(provider) != Some(revision) {
                    return Ok(None);
                }
                if let Some((result_gen, result)) = &slot.last_waiter_result
                    && *result_gen >= target_gen
                {
                    return result.clone().map_err(|message| anyhow!(message));
                }
                return Ok(None);
            }
            slot.in_flight = true;
            slot.in_flight_generation = slot.in_flight_generation.saturating_add(1);
            slot.in_flight_generation
        };

        let mut guard = InFlightGuard {
            state: &state,
            generation,
            finished: false,
        };
        let started = Instant::now();
        let result = fetcher();
        if let Err(error) = &result {
            let mut event = launcher_diagnostics::Event::new("quota.fetch_failed");
            event.provider = Some(provider.id());
            event.elapsed_ms = Some(started.elapsed().as_millis() as u64);
            event.describe_error(error.root_cause());
            event.emit();
        }
        let still_valid = self.settings.quota_revision(provider) == Some(revision);
        let outcome = if still_valid {
            if let Err(error) = self
                .history
                .record(provider, result.as_ref().ok().and_then(Option::as_ref))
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

        let should_notify = {
            let mut slot = state.slot.lock();
            slot.in_flight = false;
            let was_empty = slot
                .last_settled
                .as_ref()
                .is_some_and(|settled| settled.revision == revision && matches!(settled.result, Ok(None)));
            if still_valid {
                slot.last_settled = Some(SettledQuota {
                    at: Instant::now(),
                    revision,
                    result: outcome.clone(),
                });
            }
            slot.last_waiter_result = Some((generation, outcome.clone()));
            guard.finished = true;
            state.done.notify_all();
            still_valid && !(was_empty && matches!(outcome, Ok(None)))
        };
        if should_notify {
            self.notify_updated(provider);
        }
        outcome.map_err(|message| anyhow!(message))
    }

    /// Merge and persist a live rate-limit snapshot pushed by an active driver
    /// (such as Codex's `account/rateLimits/updated` notification) so history
    /// and all connected clients stay consistent without dropping fields the
    /// live stream omits (such as banked resets or model-scoped windows).
    pub fn record_live_update(
        &self,
        provider: ProviderKind,
        incoming: PlanUsage,
    ) -> Option<PlanUsage> {
        let revision = self.settings.quota_revision(provider)?;
        let state = self.provider_state(provider);
        let cached_previous = {
            let slot = state.slot.lock();
            slot.last_settled
                .as_ref()
                .filter(|settled| settled.revision == revision)
                .and_then(|settled| settled.result.as_ref().ok())
                .and_then(Option::as_ref)
                .cloned()
        };
        let previous = cached_previous
            .or_else(|| self.history.latest_usage(provider).ok().flatten());
        let merged = merge_live_plan_usage(previous.as_ref(), incoming);

        if let Err(error) = self.history.record(provider, Some(&merged)) {
            launcher_diagnostics::failed("quota.save_failed", error.root_cause());
            eprintln!(
                "launcher-daemon: failed to persist live quota update for {}: {error:#}",
                provider.id()
            );
        }
        {
            let mut slot = state.slot.lock();
            slot.last_settled = Some(SettledQuota {
                at: Instant::now(),
                revision,
                result: Ok(Some(merged.clone())),
            });
        }
        self.notify_updated(provider);
        Some(merged)
    }

    /// Run the daemon-owned staggered background collector until `shutdown`.
    pub fn start_scheduler(self: Arc<Self>, shutdown: Arc<AtomicBool>) {
        if let Err(error) = std::thread::Builder::new()
            .name("launcher-daemon-quota-scheduler".into())
            .spawn(move || self.run_scheduler(shutdown))
        {
            eprintln!("launcher-daemon: failed to start quota scheduler: {error}");
        }
    }

    fn run_scheduler(self: Arc<Self>, shutdown: Arc<AtomicBool>) {
        const MAX_CONCURRENT_PROBES: usize = 4;
        let start = Instant::now();
        let mut next_due: HashMap<ProviderKind, Instant> = ProviderKind::ALL
            .into_iter()
            .enumerate()
            .map(|(index, provider)| {
                let offset =
                    SCHEDULER_INITIAL_DELAY + SCHEDULER_STAGGER_STEP * index as u32;
                (provider, start + offset)
            })
            .collect();
        let mut in_flight: HashSet<ProviderKind> = HashSet::new();
        let (done_tx, done_rx) = unbounded::<(ProviderKind, Duration)>();

        while !shutdown.load(Ordering::Acquire) {
            while let Ok((provider, interval)) = done_rx.try_recv() {
                in_flight.remove(&provider);
                next_due.insert(provider, Instant::now() + interval);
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
                    if !next_due.get(&provider).is_some_and(|due| now >= *due) {
                        continue;
                    }
                    if self.settings.quota_revision(provider).is_none() {
                        next_due.insert(provider, now + SCHEDULER_DISABLED_RECHECK);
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
                            let binary_override = coordinator
                                .settings
                                .get()
                                .provider_binary_overrides
                                .get(&provider)
                                .cloned();
                            crate::command_env::ensure_shell_environment();
                            let probe = crate::model::cached_provider_probe(
                                provider,
                                binary_override.as_deref(),
                            );
                            if !probe.installed {
                                let _ = worker_tx.send((provider, SCHEDULER_UNINSTALLED_RECHECK));
                                return;
                            }
                            if worker_shutdown.load(Ordering::Acquire) {
                                let _ = worker_tx.send((provider, SCHEDULER_RETRY_INTERVAL));
                                return;
                            }
                            let outcome = coordinator.fetch(provider, None, None, false);
                            let interval = match outcome {
                                Ok(_) => crate::usage::quota_poll_interval(provider),
                                Err(_) => SCHEDULER_RETRY_INTERVAL,
                            };
                            let _ = worker_tx.send((provider, interval));
                        });
                    if spawn_result.is_err() {
                        in_flight.remove(&provider);
                        next_due.insert(provider, now + SCHEDULER_RETRY_INTERVAL);
                    }
                }
            }

            if !launched {
                match done_rx.recv_timeout(SCHEDULER_TICK) {
                    Ok((provider, interval)) => {
                        in_flight.remove(&provider);
                        next_due.insert(provider, Instant::now() + interval);
                    }
                    Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                    Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                }
            }
        }
    }
}

pub(crate) fn merge_live_plan_usage(previous: Option<&PlanUsage>, incoming: PlanUsage) -> PlanUsage {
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
    use launcher_protocol::usage::{BankedResets, PlanBalance, PlanWindow, PlanWindowLabel, PlanWindowPeriod};
    use std::sync::atomic::AtomicUsize;

    fn make_coordinator(root: &std::path::Path) -> Arc<QuotaCoordinator> {
        let settings = Arc::new(
            DaemonSettingsStore::open(root.join("settings.json")).unwrap(),
        );
        let history = Arc::new(QuotaHistoryStore::for_state_path(&root.join("app.db")));
        Arc::new(QuotaCoordinator::new(settings, history))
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
                    .fetch_with(ProviderKind::Codex, false, || {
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
            .fetch_with(ProviderKind::Codex, false, || {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(None)
            })
            .unwrap()
            .unwrap();
        assert_eq!(cached, first);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // `force = true` bypasses the cache and triggers a fresh probe.
        let forced = coordinator
            .fetch_with(ProviderKind::Codex, true, || {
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
            .fetch_with(ProviderKind::Codex, true, || Ok(Some(initial)))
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
            .record_live_update(ProviderKind::Codex, partial)
            .unwrap();
        assert_eq!(merged.windows.len(), 2);
        assert_eq!(merged.windows[0].percent, 35.0);
        assert_eq!(merged.windows[1].percent, 25.0);
        assert_eq!(merged.balances, [PlanBalance::credits(12.0)]);
        assert_eq!(merged.banked_resets.len(), 1);
        assert_eq!(merged.banked_resets[0].count, 2);

        let (samples, providers) = coordinator
            .history
            .load(ProviderKind::Codex, &[])
            .unwrap();
        assert_eq!(providers, [ProviderKind::Codex]);
        assert_eq!(samples.last().unwrap().usage.as_ref(), Some(&merged));
        drop(coordinator);
        std::fs::remove_dir_all(root).unwrap();
    }
}
