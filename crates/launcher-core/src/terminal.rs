//! Daemon-owned pseudoterminals for remote clients.
//!
//! The daemon owns the shell, cwd, and PTY. Clients only render the byte
//! stream and send input/resize controls, so a browser can operate against a
//! daemon on another machine without interpreting any daemon-side paths.

#[cfg(not(unix))]
use std::path::Path;

#[cfg(not(unix))]
use anyhow::bail;

mod registry;
mod replay;
pub(crate) use registry::Registry;

#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) enum PtyEvent<'a> {
    Output(&'a [u8]),
    Exited(Option<u32>),
    Error(String),
}

pub(crate) type Output = Box<dyn FnMut(PtyEvent<'_>) + Send>;

#[cfg(unix)]
mod platform {
    use std::io::{Read as _, Write as _};
    use std::os::fd::AsRawFd as _;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, OnceLock};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use alacritty_terminal::event::{OnResize as _, WindowSize};
    use alacritty_terminal::tty::{self, EventedReadWrite as _, Shell};
    use anyhow::{Context as _, bail};
    use parking_lot::Mutex;

    use super::{Output, PtyEvent};

    const CELL_WIDTH: u16 = 8;
    const CELL_HEIGHT: u16 = 16;
    const MIN_COLUMNS: u16 = 2;
    const MIN_ROWS: u16 = 1;
    const SHELL_SHUTDOWN_GRACE: Duration = Duration::from_millis(250);
    const CHILD_CHECK_INTERVAL: Duration = Duration::from_millis(250);

    pub struct DaemonTerminal {
        pty: Mutex<tty::Pty>,
        child_pid: libc::pid_t,
        shutdown_deadline: OnceLock<Instant>,
        stopped: Arc<AtomicBool>,
        reader: Option<JoinHandle<()>>,
    }

    impl DaemonTerminal {
        pub(crate) fn open(
            cwd: &std::path::Path,
            cols: u16,
            rows: u16,
            events: Output,
        ) -> anyhow::Result<Self> {
            let shell = crate::command_env::default_terminal_shell();
            let shell_args = crate::command_env::default_terminal_shell_args(&shell);
            Self::open_with_shell(
                cwd,
                cols,
                rows,
                events,
                Shell::new(shell.to_string_lossy().into_owned(), shell_args),
            )
        }

        pub(crate) fn open_with_shell(
            cwd: &std::path::Path,
            cols: u16,
            rows: u16,
            events: Output,
            shell: Shell,
        ) -> anyhow::Result<Self> {
            if !cwd.is_dir() {
                bail!(
                    "terminal working directory does not exist: {}",
                    cwd.display()
                );
            }

            let mut options = tty::Options {
                shell: Some(shell),
                working_directory: Some(cwd.to_owned()),
                drain_on_exit: false,
                ..Default::default()
            };
            for (name, value) in crate::command_env::shell_environment() {
                options.env.insert(
                    name.to_string_lossy().into_owned(),
                    value.to_string_lossy().into_owned(),
                );
            }
            options.env.insert("TERM".into(), "xterm-256color".into());
            options.env.insert("COLORTERM".into(), "truecolor".into());

            let size = window_size(cols, rows);
            let pty = tty::new(&options, size, 0)
                .with_context(|| format!("spawn terminal in {}", cwd.display()))?;
            let mut output = pty.file().try_clone().context("clone terminal output")?;
            let stopped = Arc::new(AtomicBool::new(false));
            let child_pid = pty.child().id() as libc::pid_t;
            let mut events = events;
            let reader_stopped = stopped.clone();
            let reader = std::thread::Builder::new()
                .name("launcher-daemon-terminal-output".into())
                .spawn(move || {
                    let mut buffer = [0_u8; 32 * 1024];
                    let mut checked = Instant::now();
                    while !reader_stopped.load(Ordering::Acquire) {
                        // A descendant can keep the slave open and writing
                        // indefinitely. Check the shell even on a busy PTY,
                        // and bound the final drain in that case.
                        if checked.elapsed() >= CHILD_CHECK_INTERVAL {
                            checked = Instant::now();
                            if let Some(exit) = child_exit(child_pid) {
                                for _ in 0..16 {
                                    match output.read(&mut buffer) {
                                        Ok(n) if n > 0 => events(PtyEvent::Output(&buffer[..n])),
                                        _ => break,
                                    }
                                }
                                events(exit);
                                break;
                            }
                        }
                        match output.read(&mut buffer) {
                            Ok(0) => {
                                // EOF can slightly precede collection of
                                // the child's status by the kernel.
                                let deadline = Instant::now() + Duration::from_millis(50);
                                loop {
                                    if let Some(exit) = child_exit(child_pid) {
                                        events(exit);
                                        break;
                                    }
                                    if Instant::now() >= deadline {
                                        events(PtyEvent::Exited(None));
                                        break;
                                    }
                                    std::thread::sleep(Duration::from_millis(1));
                                }
                                break;
                            }
                            Ok(read) => events(PtyEvent::Output(&buffer[..read])),
                            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {
                                continue;
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                // Wait in the kernel instead of waking every 4 ms per
                                // detached terminal. A descendant may hold the slave
                                // open even after the login shell exits.
                                let mut fd = libc::pollfd {
                                    fd: output.as_raw_fd(),
                                    events: libc::POLLIN,
                                    revents: 0,
                                };
                                unsafe {
                                    libc::poll(&mut fd, 1, CHILD_CHECK_INTERVAL.as_millis() as _)
                                };
                            }
                            Err(error) if error.raw_os_error() == Some(libc::EIO) => {
                                // Linux may also report EIO before the slave attaches.
                                if let Some(exit) = child_exit(child_pid) {
                                    events(exit);
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(4));
                            }
                            Err(error) => {
                                events(PtyEvent::Error(error.to_string()));
                                break;
                            }
                        }
                    }
                })
                .context("start terminal output thread")?;

            Ok(Self {
                pty: Mutex::new(pty),
                child_pid,
                shutdown_deadline: OnceLock::new(),
                stopped,
                reader: Some(reader),
            })
        }

        pub fn write(&self, data: Vec<u8>) -> anyhow::Result<()> {
            let mut pty = self.pty.lock();
            let writer = pty.writer();
            // Alacritty opens a nonblocking master. A long paste can exceed
            // the kernel queue even with a healthy shell. Continue from the
            // exact unwritten suffix, with a deadline on a stalled consumer.
            let mut remaining = data.as_slice();
            let deadline = Instant::now() + Duration::from_secs(1);
            while !remaining.is_empty() {
                if self.stopped.load(Ordering::Acquire) {
                    bail!("terminal is closing");
                }
                match writer.write(remaining) {
                    Ok(0) => bail!("terminal stopped accepting input"),
                    Ok(n) => remaining = &remaining[n..],
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            bail!("timed out writing terminal input");
                        }
                        let mut fd = libc::pollfd {
                            fd: writer.as_raw_fd(),
                            events: libc::POLLOUT,
                            revents: 0,
                        };
                        if unsafe { libc::poll(&mut fd, 1, 50) } == -1 {
                            let error = std::io::Error::last_os_error();
                            if error.kind() != std::io::ErrorKind::Interrupted {
                                return Err(error).context("wait for terminal input");
                            }
                        }
                    }
                    Err(error) => return Err(error).context("write terminal input"),
                }
            }
            Ok(())
        }

        pub fn resize(&self, cols: u16, rows: u16) {
            self.pty.lock().on_resize(window_size(cols, rows));
        }

        /// Signal a whole group of expiring terminals before waiting on any
        /// one of them. The local daemon has only a short shutdown window.
        pub(crate) fn begin_shutdown(&self) -> Instant {
            *self.shutdown_deadline.get_or_init(|| {
                self.stopped.store(true, Ordering::Release);
                if child_exit(self.child_pid).is_none() {
                    unsafe { libc::kill(self.child_pid, libc::SIGHUP) };
                }
                Instant::now() + SHELL_SHUTDOWN_GRACE
            })
        }
    }

    impl Drop for DaemonTerminal {
        fn drop(&mut self) {
            let deadline = self.begin_shutdown();
            // Alacritty's PTY destructor sends SIGHUP and then waits for the
            // child without a timeout. A shell can ignore or defer SIGHUP,
            // so bound its grace period before either join or PTY drop.
            while child_exit(self.child_pid).is_none() {
                if Instant::now() >= deadline {
                    unsafe { libc::kill(self.child_pid, libc::SIGKILL) };
                    break;
                }
                std::thread::sleep(Duration::from_millis(4));
            }
            if let Some(reader) = self.reader.take() {
                let _ = reader.join();
            }
        }
    }

    fn child_exit(child_pid: libc::pid_t) -> Option<PtyEvent<'static>> {
        // WNOWAIT leaves reaping to Alacritty's Child, keeping the PID owned
        // until its destructor has finished sending signals and waiting.
        let mut status: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                child_pid as libc::id_t,
                &mut status,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result != 0 {
            return (std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD))
                .then_some(PtyEvent::Exited(None));
        }
        if unsafe { status.si_pid() } == 0 {
            return None;
        }
        let value = unsafe { status.si_status() } as u32;
        let code = match status.si_code {
            libc::CLD_EXITED => Some(value),
            libc::CLD_KILLED | libc::CLD_DUMPED => Some(128 + value),
            _ => None,
        };
        Some(PtyEvent::Exited(code))
    }

    fn window_size(cols: u16, rows: u16) -> WindowSize {
        WindowSize {
            num_lines: rows.max(MIN_ROWS),
            num_cols: cols.max(MIN_COLUMNS),
            cell_width: CELL_WIDTH,
            cell_height: CELL_HEIGHT,
        }
    }
}

#[cfg(unix)]
pub use platform::DaemonTerminal;

#[cfg(not(unix))]
pub struct DaemonTerminal;

#[cfg(not(unix))]
impl DaemonTerminal {
    pub(crate) fn open(
        _cwd: &Path,
        _cols: u16,
        _rows: u16,
        _events: Output,
    ) -> anyhow::Result<Self> {
        bail!("daemon terminals are not supported on this platform")
    }

    pub fn write(&self, _data: Vec<u8>) -> anyhow::Result<()> {
        bail!("daemon terminals are not supported on this platform")
    }

    pub fn resize(&self, _cols: u16, _rows: u16) {}

    pub(crate) fn begin_shutdown(&self) {}
}
