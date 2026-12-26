//! Keep B's live subscription and an already fetched A listing through A's
//! replacement. The daemon currently implements PTYs only on Unix.
use super::*;
use crate::app::terminal_page::TerminalListingRequest;
use launcher_client::TerminalInfo;

type Listing = Result<Vec<TerminalInfo>, String>;

pub(super) struct Pending {
    request: TerminalListingRequest,
    reply: Listing,
    other_snapshot: Arc<Listing>,
    #[cfg(unix)]
    other_pty: Pty,
}

#[cfg(unix)]
struct Pty {
    client: DaemonClient,
    terminal: Uuid,
    runtime: Uuid,
    route: launcher_client::TerminalSubscription,
}

#[cfg(unix)]
impl Pty {
    fn create(server: &ServerContext, cwd: &Path, terminal: Uuid, runtime: Uuid) -> Self {
        let client = server.applied_connection().client;
        let route = client.subscribe_terminal(terminal, runtime).unwrap();
        let pty = Self {
            client,
            terminal,
            runtime,
            route,
        };
        pty.send(Command::CreateTerminal {
            cwd: cwd.to_owned(),
            cols: 80,
            rows: 24,
        });
        pty
    }

    fn send(&self, command: Command) {
        self.client
            .request(self.terminal, self.runtime, command)
            .unwrap();
    }

    // Check the first control frame on this socket, ignoring the login
    // shell's prompts and welcome text, which vary by platform.
    fn resize(&self, cols: u16) {
        self.send(Command::ResizeTerminal { cols, rows: 24 });
        let start = Instant::now();
        loop {
            let remaining = Duration::from_secs(10).saturating_sub(start.elapsed());
            let event = self.route.events().recv_timeout(remaining).unwrap().event;
            match event.kind.as_str() {
                "terminalControl" => {
                    assert_eq!(event.payload["cols"], cols);
                    assert_eq!(event.payload["writable"], true);
                    break;
                }
                "terminalAttached" | "terminalOutput" | "terminalReady" => {}
                kind => panic!("unexpected terminal event {kind}"),
            }
        }
    }
}

#[cfg(unix)]
impl Drop for Pty {
    fn drop(&mut self) {
        // Close only the shells this fixture owns, including on test failure.
        let close = || {
            self.client
                .request(self.terminal, self.runtime, Command::CloseTerminal)
        };
        if close().is_err() && !self.client.is_disconnected() {
            // Failure while detached: reclaim the unowned lease, never a
            // different writer's, before requesting cleanup.
            let _ = self.client.request(
                self.terminal,
                self.runtime,
                Command::AttachTerminal {
                    after_sequence: 0,
                    take_control: false,
                    claim_if_free: true,
                },
            );
            let _ = close();
        }
    }
}

fn fetch(server: &mut ServerContext, workspace: &Path) -> Arc<Listing> {
    let cwd = workspace.to_owned();
    let request = server.directory_terminals.begin(cwd.clone()).unwrap();
    let result = request.fetch();
    assert!(server.finish_terminal_listing(request, result));
    server.directory_terminals.snapshot(&cwd).unwrap()
}

pub(super) fn exercise(a: &mut ServerContext, b: &mut ServerContext, workspace: &Path) -> Pending {
    let cwd = workspace.to_owned();
    #[cfg(unix)]
    let (first, second) = {
        let (id, runtime) = (Uuid::new_v4(), Uuid::new_v4());
        let first = Pty::create(a, workspace, id, runtime);
        let second = Pty::create(b, workspace, id, runtime);
        first.resize(91);
        second.resize(109);
        // Closing a managed view releases only its writer lease.
        first.send(Command::DetachTerminal);
        (first, second)
    };

    // Even matching generations for the same directory cannot authorize a
    // foreign receipt to fill or abandon the other request.
    let wrong = a.directory_terminals.begin(cwd.clone()).unwrap();
    let right = b.directory_terminals.begin(cwd.clone()).unwrap();
    let reply = wrong.fetch();
    assert!(!b.finish_terminal_listing(wrong, reply));
    assert!(b.directory_terminals.is_loading(&cwd));
    let reply = right.fetch();
    assert!(b.finish_terminal_listing(right, reply));
    let other_snapshot = b.directory_terminals.snapshot(&cwd).unwrap();
    a.directory_terminals.clear();
    let snapshot = fetch(a, workspace);

    #[cfg(unix)]
    {
        let [left] = snapshot.as_ref().as_ref().unwrap().as_slice() else {
            panic!("expected A's PTY")
        };
        let [right] = other_snapshot.as_ref().as_ref().unwrap().as_slice() else {
            panic!("expected B's PTY")
        };
        assert_eq!(
            (left.terminal_id, left.runtime_id),
            (right.terminal_id, right.runtime_id)
        );
        assert_eq!(
            (left.cols, left.has_writer, left.exited),
            (91, false, false)
        );
        assert_eq!(
            (right.cols, right.has_writer, right.exited),
            (109, true, false)
        );
        let a_source = a.applied_connection();
        let b_source = b.applied_connection();
        assert!(b.terminal_attachment(&a_source, left).is_none());
        let a_target = a.terminal_attachment(&a_source, left).unwrap();
        let b_target = b.terminal_attachment(&b_source, right).unwrap();
        assert_ne!(a_target.id, b_target.id);
    }
    #[cfg(not(unix))]
    assert!(snapshot.is_err() && other_snapshot.is_err());

    // Complete another real RPC now but deliver it after the epoch changes.
    a.directory_terminals.invalidate_path(&cwd);
    let request = a.directory_terminals.begin(cwd).unwrap();
    let reply = request.fetch();
    #[cfg(unix)]
    assert_eq!(reply.as_ref().unwrap()[0].cols, 91);
    #[cfg(unix)]
    {
        first.send(Command::AttachTerminal {
            after_sequence: 0,
            take_control: false,
            claim_if_free: true,
        });
        drop(first);
        second.resize(111);
    }
    Pending {
        request,
        reply,
        other_snapshot,
        #[cfg(unix)]
        other_pty: second,
    }
}

pub(super) fn after_reconnect(
    a: &mut ServerContext,
    b: &mut ServerContext,
    workspace: &Path,
    pending: Pending,
) {
    let cwd = workspace.to_owned();
    assert!(a.directory_terminals.snapshot(&cwd).is_none());
    assert!(Arc::ptr_eq(
        &b.directory_terminals.snapshot(&cwd).unwrap(),
        &pending.other_snapshot
    ));
    let fresh = a.directory_terminals.begin(cwd.clone()).unwrap();
    assert!(!a.finish_terminal_listing(pending.request, pending.reply));
    assert!(a.directory_terminals.is_loading(&cwd));
    let result = fresh.fetch();
    #[cfg(unix)]
    assert!(result.as_ref().unwrap().is_empty());
    assert!(a.finish_terminal_listing(fresh, result));

    #[cfg(unix)]
    {
        pending.other_pty.resize(117);
        b.directory_terminals.clear();
        let snapshot = fetch(b, workspace);
        let [info] = snapshot.as_ref().as_ref().unwrap().as_slice() else {
            panic!("B lost its PTY")
        };
        assert_eq!(
            (info.cols, info.has_writer, info.exited),
            (117, true, false)
        );
        drop(pending.other_pty);
        b.directory_terminals.clear();
        assert!(fetch(b, workspace).as_ref().as_ref().unwrap().is_empty());
    }
}
