//! Application ownership. A connection has one consumer of the catalog and
//! command errors, even while its window is hidden or another host has focus.
use super::*;
use crate::daemon::ServerTarget;
use launcher_client::{DaemonSupervisor, profiles::ServerKey};
use std::collections::{BTreeMap, btree_map::Entry};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) struct SessionKey {
    pub(super) server: ServerKey,
    pub(super) session_id: Uuid,
}

const TASK_PREFIX: &str = "launcher-task:";

impl SessionKey {
    pub(super) fn notification_tag(self) -> String {
        format!("{TASK_PREFIX}{}:{}", self.server, self.session_id)
    }
}

pub(super) struct Connections<T> {
    // A reserved slot covers the interval between starting the supervisor
    // and GPUI constructing its view. No other opener may start a worker.
    slots: BTreeMap<ServerKey, Option<T>>,
    focused: Option<ServerKey>,
}

impl<T> Default for Connections<T> {
    fn default() -> Self {
        Self {
            slots: BTreeMap::new(),
            focused: None,
        }
    }
}

impl<T> Connections<T> {
    pub(super) fn connect(
        &mut self,
        key: ServerKey,
        start: impl FnOnce() -> anyhow::Result<DaemonSupervisor>,
    ) -> anyhow::Result<Option<(server::ServerContext, server::Startup)>> {
        let Entry::Vacant(slot) = self.slots.entry(key) else {
            return Ok(None);
        };
        let daemon = start()?;
        anyhow::ensure!(
            daemon.is_remote() || key == ServerKey::LOCAL,
            "invalid child owner"
        );
        let context = server::ServerContext::open(key, daemon);
        slot.insert(None);
        Ok(Some(context))
    }

    pub(super) fn bind(&mut self, key: ServerKey, binding: T) {
        let slot = self.slots.get_mut(&key).expect("connection reserved");
        assert!(slot.is_none(), "a server already has a workbench");
        *slot = Some(binding);
        self.focused.get_or_insert(key);
    }

    pub(super) fn get(&self, key: ServerKey) -> Option<&T> {
        self.slots.get(&key)?.as_ref()
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (ServerKey, &T)> {
        self.slots
            .iter()
            .filter_map(|(&key, entry)| Some((key, entry.as_ref()?)))
    }

    pub(super) fn focus(&mut self, key: ServerKey) {
        if self.get(key).is_some() {
            self.focused = Some(key);
        }
    }

    pub(super) fn focused(&self) -> Option<&T> {
        self.get(self.focused?)
    }

    /// Unregister only this host. Dropping the returned owner tears down
    /// subscriptions. This never edits credentials or shuts down a remote.
    pub(super) fn disconnect(&mut self, key: ServerKey) -> Option<T> {
        let removed = self.slots.remove(&key)?;
        if self.focused == Some(key) {
            let next = self.iter().next().map(|(key, _)| key);
            self.focused = next;
        }
        removed
    }

    pub(super) fn notification(&self, tag: &str) -> Option<SessionKey> {
        let value = tag.strip_prefix(TASK_PREFIX)?;
        let (server, session_id) = match value.split_once(':') {
            Some((server, session)) => (server.parse().ok()?, session.parse().ok()?),
            // A pre-registry tag is ambiguous even if just one of two
            // connected catalogs currently contains the task (one may be offline).
            None if self.slots.len() == 1 => {
                (*self.slots.first_key_value()?.0, value.parse().ok()?)
            }
            None => return None,
        };
        self.get(server)?;
        Some(SessionKey { server, session_id })
    }
}

pub(super) struct Device {
    preferences: RefCell<DevicePreferences>,
    store: RefCell<DeviceStore>,
}

impl Device {
    pub(super) fn read(&self) -> std::cell::Ref<'_, DevicePreferences> {
        self.preferences.borrow()
    }

    pub(super) fn edit(&self) -> std::cell::RefMut<'_, DevicePreferences> {
        self.preferences.borrow_mut()
    }

    pub(super) fn save(&self) -> std::io::Result<()> {
        self.store.borrow_mut().save(&self.preferences.borrow())
    }
}

pub(crate) struct DesktopStartup {
    pub(super) device: Rc<Device>,
    pub(super) server: server::ServerContext,
    pub(super) startup: server::Startup,
    pub(super) daemon_hostname: String,
    pub(super) label: String,
}

impl DesktopStartup {
    pub(crate) fn window_state(&self) -> Option<PersistedWindowState> {
        self.device.read().window_state
    }

    pub(crate) fn is_remote(&self) -> bool {
        self.server.daemon.is_remote()
    }
}

#[derive(Clone)]
pub(super) struct Workbench {
    pub(super) root: Entity<Launcher>,
    pub(super) label: String,
    window: gpui::AnyWindowHandle,
}

pub(crate) struct Desktop {
    pub(super) servers: Connections<Workbench>,
    pub(super) exit: quit::ExitState,
    device: Rc<Device>,
    daemon_hostname: String,
}

impl gpui::Global for Desktop {}

impl Desktop {
    pub(crate) fn start(token: Option<String>) -> anyhow::Result<(Self, DesktopStartup)> {
        let target = ServerTarget::from_environment(token)?;
        let (store, preferences) = DeviceStore::open();
        crate::i18n::set_language(preferences.language);
        let mut desktop = Self {
            servers: Connections::default(),
            exit: quit::ExitState::default(),
            device: Rc::new(Device {
                preferences: RefCell::new(preferences),
                store: RefCell::new(store),
            }),
            daemon_hostname: crate::daemon::local_hostname().unwrap_or_else(|| "this-mac".into()),
        };
        let startup = desktop.connect(target)?.expect("first connection");
        Ok((desktop, startup))
    }

    fn connect(&mut self, target: ServerTarget) -> anyhow::Result<Option<DesktopStartup>> {
        let key = target.key();
        let label = match &target {
            ServerTarget::Local => self.daemon_hostname.clone(),
            ServerTarget::Remote(profile) => profile.display_name().to_owned(),
        };
        let Some((server, startup)) = self.servers.connect(key, || target.start())? else {
            self.focus(key);
            return Ok(None);
        };
        Ok(Some(DesktopStartup {
            label,
            device: self.device.clone(),
            server,
            startup,
            daemon_hostname: self.daemon_hostname.clone(),
        }))
    }

    pub(super) fn bind(
        &mut self,
        key: ServerKey,
        label: String,
        window: gpui::AnyWindowHandle,
        root: Entity<Launcher>,
    ) {
        self.servers.bind(
            key,
            Workbench {
                root,
                window,
                label,
            },
        );
    }

    pub(super) fn focus(&mut self, key: ServerKey) {
        self.servers.focus(key);
    }

    pub(crate) fn reopen(cx: &mut App) {
        if let Some(view) = cx
            .try_global::<Self>()
            .and_then(|app| app.servers.focused())
            .cloned()
        {
            let _ = view
                .window
                .update(cx, |_, window, _| window.activate_window());
        }
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    pub(super) fn close_window(window: &mut Window, cx: &mut App) {
        let root = cx
            .global::<Self>()
            .servers
            .iter()
            .find(|(_, view)| view.window == window.window_handle())
            .map(|(_, view)| view.root.clone());
        if let Some(root) = root {
            root.update(cx, |this, cx| this.close_workbench(window, cx));
        }
    }

    pub(crate) fn install(self, cx: &mut App) {
        let device = self.device.clone();
        let (wake, saves) = smol::channel::bounded(1);
        device.store.borrow_mut().set_save_wake(wake);
        cx.set_global(self);
        // Device writes have their own wakeup and retry timer. Disconnecting
        // the first host must not strand the device's preference writer.
        cx.spawn(async move |cx| {
            while saves.recv().await.is_ok() {
                loop {
                    let result = device.store.borrow_mut().poll_saves(&device.read());
                    if let Err(error) = result {
                        launcher_diagnostics::failed("preferences.save_failed", &error);
                        cx.update(|cx| {
                            if let Some(view) = cx.global::<Desktop>().servers.focused().cloned() {
                                view.root.update(cx, |this, cx| {
                                    this.show_toast(tr!("errors.save_local_state", error = error));
                                    cx.notify();
                                });
                            }
                        });
                    }
                    let Some(delay) = device.store.borrow().save_retry_delay() else {
                        break;
                    };
                    cx.background_executor().timer(delay).await;
                }
            }
        })
        .detach();

        cx.on_action(|_: &crate::Quit, cx| {
            // Action dispatch temporarily takes the active window out of
            // GPUI's table. Resolve its handle after that update has returned.
            cx.defer(|cx| {
                let Some(view) = cx.global::<Self>().servers.focused().cloned() else {
                    cx.quit();
                    return;
                };
                let _ = view.window.update(cx, |_, window, cx| {
                    view.root
                        .update(cx, |this, cx| this.request_quit(window, cx));
                });
            });
        });
        cx.on_system_notification_response(|response, cx| {
            let servers = &cx.global::<Self>().servers;
            let Some(target) = servers.notification(&response.tag) else {
                return;
            };
            let Some(view) = servers.get(target.server).cloned() else {
                return;
            };
            if view
                .window
                .update(cx, |_, window, cx| {
                    view.root
                        .update(cx, |this, cx| this.open_task_from_notification(target, cx));
                    window.activate_window();
                    cx.activate(true);
                })
                .is_ok()
            {
                cx.dismiss_system_notification(&response.tag).detach();
            }
        });

        if let Some(events) = cx
            .global::<crate::updater::UpdaterState>()
            .0
            .as_ref()
            .map(|u| u.events())
        {
            cx.spawn(async move |cx| {
                while let Ok(event) = events.recv().await {
                    cx.update(|cx| Self::updater_event(event, cx));
                }
            })
            .detach();
        }
        cx.on_window_closed(|cx, id| {
            let servers = &cx.global::<Self>().servers;
            let key = servers
                .iter()
                .find(|(_, view)| view.window.window_id() == id)
                .map(|(key, _)| key);
            let Some(key) = key else { return }; // An auxiliary viewer closed.
            // Retain the final workbench until quit snapshots have been taken.
            // A separate preview window must not strand its owner.
            #[cfg(not(target_os = "macos"))]
            if servers.iter().count() == 1 {
                cx.quit();
                return;
            }
            if let Some(view) = cx.global_mut::<Self>().servers.disconnect(key) {
                view.root.update(cx, |this, cx| this.host_images.clear(cx));
            }
        })
        .detach();
        cx.on_app_quit(|cx| {
            launcher_diagnostics::Event::new("desktop.quit_requested").emit();
            let desktop = cx.global_mut::<Self>();
            if let Some(reservation) = desktop.exit.child_drain.take() {
                reservation.commit();
            }
            let preferences = desktop
                .device
                .store
                .borrow()
                .flush_on_quit(&desktop.device.read());
            let roots = desktop
                .servers
                .iter()
                .map(|(_, view)| view.root.clone())
                .collect::<Vec<_>>();
            let flushes = roots
                .into_iter()
                .map(|root| {
                    root.update(cx, |this, cx| {
                        this.capture_current_composer_draft(cx);
                        this.server.flush_on_quit()
                    })
                })
                .collect::<Vec<_>>();
            async move {
                let (result, _) = futures::join!(preferences, futures::future::join_all(flushes));
                if let Err(error) = result {
                    launcher_diagnostics::failed("preferences.save_failed", &error);
                }
            }
        })
        .detach();
    }

    fn updater_event(event: crate::updater::UpdaterEvent, cx: &mut App) {
        // Consume the app channel once. Only the foreground owner answers an
        // installer or shows a toast. Mirror its resulting status elsewhere.
        let servers = &cx.global::<Self>().servers;
        let Some(current) = servers.focused().cloned() else {
            return;
        };
        let others = servers
            .iter()
            .filter(|(_, v)| v.window != current.window)
            .map(|(_, v)| v.root.clone())
            .collect::<Vec<_>>();
        let status = current.root.update(cx, |this, cx| {
            this.handle_updater_event(event, cx);
            this.updater_status
        });
        for root in others {
            root.update(cx, |this, cx| {
                if this.updater_status != status {
                    this.updater_status = status;
                    this.reset_updater_button_animation();
                    cx.notify();
                }
            });
        }
    }
}

impl Launcher {
    pub(super) fn window_active(&self, cx: &App) -> bool {
        cx.global::<Desktop>()
            .servers
            .get(self.server.key())
            .is_some_and(|view| Some(view.window) == cx.active_window())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_are_scoped_and_offline_or_unknown_targets_never_fall_back_to_focus() {
        let a = ServerKey::LOCAL;
        let b = ServerKey::new();
        let task = SessionKey {
            server: a,
            session_id: Uuid::new_v4(),
        };
        let remote = SessionKey { server: b, ..task };
        let legacy = format!("{TASK_PREFIX}{}", task.session_id);
        let mut registry = Connections::<u8>::default();
        registry.slots.insert(a, None);
        assert_eq!(registry.notification(&task.notification_tag()), None);
        registry.bind(a, 1);
        assert_eq!(registry.notification(&legacy), Some(task));
        assert_eq!(registry.notification(&remote.notification_tag()), None);
        registry.slots.insert(b, None);
        assert_eq!(registry.notification(&legacy), None);
        registry.bind(b, 2);
        registry.focus(b);
        assert_eq!(registry.notification(&task.notification_tag()), Some(task));
        assert_eq!(
            registry.notification(&remote.notification_tag()),
            Some(remote)
        );
        assert_eq!(registry.focused(), Some(&2));
        assert_eq!(registry.notification(&legacy), None);
        assert_eq!(registry.notification(&task.session_id.to_string()), None);
        assert_eq!(registry.notification("launcher-task:not-a-uuid"), None);
        assert_eq!(
            registry.notification(&format!("{}:extra", task.notification_tag())),
            None
        );
        assert_eq!(registry.disconnect(b), Some(2));
        assert_eq!(registry.focused(), Some(&1));
        assert_eq!(registry.notification(&remote.notification_tag()), None);
    }

    #[test]
    fn failed_connection_does_not_reserve_the_profile() {
        let mut registry = Connections::<()>::default();
        let key = ServerKey::new();
        for _ in 0..2 {
            assert!(registry.connect(key, || anyhow::bail!("offline")).is_err());
        }
        assert!(registry.slots.is_empty());
    }
}
