//! The single reader of catalog and settings notifications for a server.
//! Dropping the context also wakes a worker waiting on an offline supervisor.
use super::catalog::{RemoteTaskStateSnapshot, load_remote_task_state};
use super::*;
use crossbeam_channel::{bounded, select};
use launcher_client::{Command, DaemonSettings, ResponsePayload};

type CatalogResult = (Connection, Result<RemoteTaskStateSnapshot, String>);

pub(super) struct ServerSync {
    _stop: Sender<()>,
    catalog: Receiver<CatalogResult>,
    settings: Receiver<(Connection, DaemonSettings)>,
    providers: Receiver<(Connection, ProviderKind)>,
    quotas: Receiver<(Connection, ProviderKind)>,
}

impl ServerSync {
    pub(super) fn start(
        key: ServerKey,
        daemon: &DaemonSupervisor,
        wake: smol::channel::Sender<()>,
    ) -> Self {
        let clients = daemon.subscribe_clients();
        let (shutdown, stop) = bounded(0);
        let (catalog_tx, catalog) = unbounded();
        let (settings_tx, settings) = unbounded();
        let (provider_tx, providers) = unbounded();
        let (quota_tx, quotas) = unbounded();
        std::thread::Builder::new()
            .name("launcher-task-state-sync".into())
            .spawn(move || {
                let mut client = select! {
                    recv(stop) -> _ => return,
                    recv(clients) -> result => match result { Ok(c) => c, Err(_) => return },
                };
                loop {
                    while let Ok(newer) = clients.try_recv() { client = newer; }
                    let source = Connection { key, client: client.clone() };
                    let revisions = client.subscribe_task_state();
                    let settings_revisions = client.subscribe_settings_changes();
                    let provider_changes = client.subscribe_provider_config_changes();
                    let quota_updates = client.subscribe_quota_updates();
                    let refresh_settings = || {
                        if let Ok(ResponsePayload::Settings { settings }) =
                            client.request(Uuid::nil(), Uuid::nil(), Command::GetSettings)
                        {
                            let _ = settings_tx.send((source.clone(), settings));
                        }
                    };
                    let mut result = load_remote_task_state(&client, true).map_err(|e| e.to_string());
                    if !client.is_disconnected() {
                        refresh_settings();
                        if let Ok(snapshot) = &mut result
                            && let Ok(ResponsePayload::ComposerDrafts { drafts }) =
                                client.request(Uuid::nil(), Uuid::nil(), Command::LoadComposerDrafts)
                        {
                            snapshot.drafts = Some(drafts);
                        }
                    }
                    if catalog_tx.send((source.clone(), result)).is_err() { return; }
                    signal_event_pump(&wake);
                    let replacement = loop {
                        select! {
                            recv(stop) -> _ => return,
                            recv(clients) -> replacement => break replacement.ok(),
                            recv(revisions) -> revision => {
                                if revision.is_err() { break None; }
                                while revisions.try_recv().is_ok() {}
                                let result = load_remote_task_state(&client, false).map_err(|e| e.to_string());
                                if catalog_tx.send((source.clone(), result)).is_err() { return; }
                            }
                            recv(settings_revisions) -> revision => {
                                if revision.is_err() { break None; }
                                while settings_revisions.try_recv().is_ok() {}
                                refresh_settings();
                            }
                            recv(provider_changes) -> provider => {
                                let Ok(provider) = provider else { break None; };
                                if provider_tx.send((source.clone(), provider)).is_err() { return; }
                            }
                            recv(quota_updates) -> provider => {
                                let Ok(provider) = provider else { break None; };
                                if quota_tx.send((source.clone(), provider)).is_err() { return; }
                            }
                        }
                        signal_event_pump(&wake);
                    };
                    // A managed replacement can close the socket before
                    // publishing its successor. Wait for that publication.
                    client = match replacement {
                        Some(client) => client,
                        None => select! {
                            recv(stop) -> _ => return,
                            recv(clients) -> result => match result { Ok(c) => c, Err(_) => return },
                        },
                    };
                }
            })
            .inspect_err(|error| launcher_diagnostics::failed("state.sync_start_failed", error))
            .ok();
        Self {
            _stop: shutdown,
            catalog,
            settings,
            providers,
            quotas,
        }
    }

    pub(super) fn next_catalog(&self) -> Option<CatalogResult> {
        // Collapse ordinary list updates only. Recovery snapshots release
        // buffered events and must each reach the reducer in order.
        let mut latest = self.catalog.try_recv().ok()?;
        while latest
            .1
            .as_ref()
            .is_ok_and(|snapshot| !snapshot.needs_ordered_delivery())
        {
            let Ok(next) = self.catalog.try_recv() else {
                break;
            };
            latest = next;
        }
        Some(latest)
    }
}

impl ServerContext {
    /// Some reports an accepted settings update. The flag tells the view
    /// whether provider discovery must be invalidated.
    pub(in crate::app) fn drain_settings(&mut self) -> Option<bool> {
        let (_, settings) = self
            .sync
            .settings
            .try_iter()
            .filter(|(source, _)| self.accepts(source))
            .last()?;
        if self.daemon.has_pending_settings() {
            // A reconnect or the echo of an earlier toggle can precede
            // the latest write's ACK. Keep the local edit until then.
            return None;
        }
        let providers_changed = self.state.disabled_providers != settings.disabled_providers
            || self.state.provider_binary_overrides != settings.provider_binary_overrides;
        self.daemon.sync_observed_settings(settings.clone());
        self.state.apply_daemon_settings(settings);
        Some(providers_changed)
    }

    pub(in crate::app) fn drain_provider_changes(&self) -> HashSet<ProviderKind> {
        self.sync
            .providers
            .try_iter()
            .filter_map(|(source, provider)| self.accepts(&source).then_some(provider))
            .collect()
    }

    pub(in crate::app) fn drain_quota_updates(&self) -> HashSet<ProviderKind> {
        self.sync
            .quotas
            .try_iter()
            .filter_map(|(source, provider)| self.accepts(&source).then_some(provider))
            .collect()
    }
}
