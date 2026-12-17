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
#[derive(Clone)]
pub(crate) struct Shell {
    pub program: std::path::PathBuf,
    pub args: Vec<String>,
}

#[cfg(unix)]
mod platform {
    use std::fs::File;
    use std::io::{Read as _, Write as _};
    use std::os::fd::{AsRawFd as _, OwnedFd};
    use std::os::unix::process::CommandExt as _;
    use std::process::{Child, Command};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, OnceLock};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use anyhow::{Context as _, bail};
    use parking_lot::Mutex;
    use rustix_openpty::rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
    use rustix_openpty::rustix::termios::{self, Winsize};

    use super::{Output, PtyEvent, Shell};

    const CELL_WIDTH: u16 = 8;
    const CELL_HEIGHT: u16 = 16;
    const MIN_COLUMNS: u16 = 2;
    const MIN_ROWS: u16 = 1;
    const SHELL_SHUTDOWN_GRACE: Duration = Duration::from_millis(250);
    const CHILD_CHECK_INTERVAL: Duration = Duration::from_millis(250);
    const INPUT_STALL_TIMEOUT: Duration = Duration::from_secs(4);
    const INPUT_TOTAL_TIMEOUT: Duration = Duration::from_secs(15);

    pub struct DaemonTerminal {
        writer: Mutex<File>,
        child: Child,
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
                Shell {
                    program: shell,
                    args: shell_args,
                },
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

            // We poll this shell with waitid. Alacritty's evented PTY also
            // registers a socket for every SIGCHLD in the daemon. Without its
            // event loop those sockets fill and can block the signal handler
            // on macOS, even for unrelated Git children.
            let pty = rustix_openpty::openpty(None, Some(&window_size(cols, rows)))
                .context("open pseudoterminal")?;
            let writer = File::from(pty.controller);
            fcntl_setfl(&writer, fcntl_getfl(&writer)? | OFlags::NONBLOCK)?;
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            if let Ok(mut attrs) = termios::tcgetattr(&pty.user) {
                attrs.input_modes.insert(termios::InputModes::IUTF8);
                let _ = termios::tcsetattr(&pty.user, termios::OptionalActions::Now, &attrs);
            }
            let mut output = writer.try_clone().context("clone terminal output")?;
            let child = spawn_shell(shell, cwd, pty.user)
                .with_context(|| format!("spawn terminal in {}", cwd.display()))?;
            let child_pid = child.id() as libc::pid_t;
            // Own the child before starting the reader so thread creation
            // failure follows the same bounded shutdown and reap path.
            let mut terminal = Self {
                writer: Mutex::new(writer),
                child,
                shutdown_deadline: OnceLock::new(),
                stopped: Arc::new(AtomicBool::new(false)),
                reader: None,
            };
            let mut events = events;
            let reader_stopped = terminal.stopped.clone();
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

            terminal.reader = Some(reader);
            Ok(terminal)
        }

        pub fn write(&self, data: Vec<u8>) -> anyhow::Result<()> {
            let mut writer = self.writer.lock();
            // Report the accepted prefix. Retrying the whole paste could
            // execute commands twice, and even its suffix may be unsafe.
            let mut written = 0;
            self.write_input(&mut writer, &data, &mut written)
                .map_err(|error| {
                    let message = format!(
                        "{error} (terminal accepted {written}/{} input bytes)",
                        data.len()
                    );
                    error.context(message)
                })
        }

        fn write_input(
            &self,
            writer: &mut File,
            data: &[u8],
            written: &mut usize,
        ) -> anyhow::Result<()> {
            // A slow shell can fill the nonblocking master repeatedly. Reset
            // the stall timer on progress, but cap total mailbox occupancy.
            let start = Instant::now();
            let mut deadline = start + INPUT_STALL_TIMEOUT;
            while *written < data.len() {
                if self.stopped.load(Ordering::Acquire) {
                    bail!("terminal is closing");
                }
                if Instant::now() >= deadline {
                    bail!("timed out writing terminal input");
                }
                match writer.write(&data[*written..]) {
                    Ok(0) => bail!("terminal stopped accepting input"),
                    Ok(n) => {
                        *written += n;
                        deadline =
                            (Instant::now() + INPUT_STALL_TIMEOUT).min(start + INPUT_TOTAL_TIMEOUT);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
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

        pub fn resize(&self, cols: u16, rows: u16) -> anyhow::Result<()> {
            termios::tcsetwinsize(&*self.writer.lock(), window_size(cols, rows))
                .context("resize terminal")
        }

        /// Signal a whole group of expiring terminals before waiting on any
        /// one of them. The local daemon has only a short shutdown window.
        pub(crate) fn begin_shutdown(&self) -> Instant {
            *self.shutdown_deadline.get_or_init(|| {
                self.stopped.store(true, Ordering::Release);
                let pid = self.child.id() as libc::pid_t;
                if child_exit(pid).is_none() {
                    unsafe { libc::kill(pid, libc::SIGHUP) };
                }
                Instant::now() + SHELL_SHUTDOWN_GRACE
            })
        }
    }

    impl Drop for DaemonTerminal {
        fn drop(&mut self) {
            let deadline = self.begin_shutdown();
            // A shell can ignore or defer SIGHUP. Bound its grace period.
            while child_exit(self.child.id() as libc::pid_t).is_none() {
                if Instant::now() >= deadline {
                    let _ = self.child.kill();
                    break;
                }
                std::thread::sleep(Duration::from_millis(4));
            }
            if let Some(reader) = self.reader.take() {
                let _ = reader.join();
            }
            // The reader can no longer observe the PID. Reap exactly once.
            let _ = self.child.wait();
        }
    }

    fn spawn_shell(shell: Shell, cwd: &std::path::Path, slave: OwnedFd) -> std::io::Result<Child> {
        let mut command = Command::new(shell.program);
        command
            .args(shell.args)
            .current_dir(cwd)
            .stdin(slave.try_clone()?)
            .stdout(slave.try_clone()?)
            .stderr(slave)
            .env("ALACRITTY_WINDOW_ID", "0")
            .env("WINDOWID", "0")
            .envs(crate::command_env::terminal_environment())
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .env_remove("XDG_ACTIVATION_TOKEN")
            .env_remove("DESKTOP_STARTUP_ID");
        // SAFETY: stdio already points to the slave. Only perform child-side
        // session, controlling tty and signal setup between fork and exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1
                    || libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0) == -1
                {
                    return Err(std::io::Error::last_os_error());
                }
                for signal in [
                    libc::SIGCHLD,
                    libc::SIGHUP,
                    libc::SIGINT,
                    libc::SIGQUIT,
                    libc::SIGTERM,
                    libc::SIGALRM,
                ] {
                    if libc::signal(signal, libc::SIG_DFL) == libc::SIG_ERR {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        crate::command_env::spawn(&mut command)
    }

    fn child_exit(child_pid: libc::pid_t) -> Option<PtyEvent<'static>> {
        // WNOWAIT keeps the PID reserved until Drop finishes signalling.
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

    fn window_size(cols: u16, rows: u16) -> Winsize {
        let rows = rows.max(MIN_ROWS);
        let cols = cols.max(MIN_COLUMNS);
        Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: cols.saturating_mul(CELL_WIDTH),
            ws_ypixel: rows.saturating_mul(CELL_HEIGHT),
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

    pub fn resize(&self, _cols: u16, _rows: u16) -> anyhow::Result<()> {
        bail!("daemon terminals are not supported on this platform")
    }

    pub(crate) fn begin_shutdown(&self) {}
}
