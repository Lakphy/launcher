//! Shell identity and view events shared by Ghostty and Alacritty.
use super::TerminalView;
use gpui::Context;
use launcher_client::{DaemonClient, DaemonSupervisor, TerminalInfo, profiles::ServerKey};
use uuid::Uuid;

/// Wire ids only identify one shell on one server. Pane ids are local to
/// the UI and survive restarting that shell.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct TerminalId {
    pub(crate) server: ServerKey,
    pub(super) terminal: Uuid,
    pub(super) runtime: Uuid,
}

impl TerminalId {
    pub(crate) fn from_info(server: ServerKey, info: &TerminalInfo) -> Self {
        Self {
            server,
            terminal: info.terminal_id,
            runtime: info.runtime_id,
        }
    }

    fn fresh(server: ServerKey) -> Self {
        Self {
            server,
            terminal: Uuid::new_v4(),
            runtime: Uuid::new_v4(),
        }
    }
}

/// The worker follows only this supervisor. A directory attachment must
/// start on the socket that listed it, even if mounting the view was delayed.
#[derive(Clone)]
pub(crate) struct TerminalTarget {
    pub(crate) id: TerminalId,
    pub(super) daemon: DaemonSupervisor,
    pub(super) source: Option<DaemonClient>,
}

impl TerminalTarget {
    pub(crate) fn create(server: ServerKey, daemon: DaemonSupervisor) -> Self {
        Self {
            id: TerminalId::fresh(server),
            daemon,
            source: None,
        }
    }

    pub(crate) fn attach(id: TerminalId, daemon: DaemonSupervisor, source: DaemonClient) -> Self {
        Self {
            id,
            daemon,
            source: Some(source),
        }
    }

    pub(super) fn restart(&mut self) {
        self.id = TerminalId::fresh(self.id.server);
        self.source = None;
    }
}

pub(crate) enum TerminalViewEvent {
    Focused,
    #[cfg(not(launcher_ghostty))]
    Metadata,
    OpenLink {
        id: TerminalId,
        client: DaemonClient,
        target: String,
    },
}

impl TerminalView {
    pub(super) fn emit_link(&self, target: String, cx: &mut Context<Self>) {
        if let Some(client) = self.source() {
            cx.emit(TerminalViewEvent::OpenLink {
                id: self.target.id,
                client: client.clone(),
                target,
            });
        }
    }

    pub(crate) fn server_key(&self) -> ServerKey {
        self.target.id.server
    }

    pub(crate) fn daemon_terminal_id(&self) -> TerminalId {
        self.target.id
    }

    /// A replacement socket can resume this view only within the original
    /// daemon epoch. An exited view from a prior worker must not steal focus
    /// from a newly listed shell, even when both wire ids were reused.
    pub(crate) fn matches_target(&self, target: &TerminalTarget) -> bool {
        self.target.id == target.id
            && match (&self.target.source, &target.source) {
                (Some(a), Some(b)) => a.daemon_info().epoch == b.daemon_info().epoch,
                _ => true,
            }
    }

    pub(super) fn source(&self) -> Option<&DaemonClient> {
        self.target.source.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_wire_ids_and_directory_are_distinct_across_hosts_and_restarts() {
        let a = ServerKey::new();
        let b = ServerKey::new();
        let mut info = TerminalInfo {
            terminal_id: Uuid::new_v4(),
            runtime_id: Uuid::new_v4(),
            cwd: "workspace".into(),
            cols: 120,
            rows: 36,
            has_writer: false,
            keep_alive: true,
            exited: false,
        };
        let original = TerminalId::from_info(a, &info);
        assert_ne!(original, TerminalId::from_info(b, &info));
        info.has_writer = true;
        info.cols = 80;
        assert_eq!(original, TerminalId::from_info(a, &info));
        info.runtime_id = Uuid::new_v4();
        assert_ne!(original, TerminalId::from_info(a, &info));
    }
}
