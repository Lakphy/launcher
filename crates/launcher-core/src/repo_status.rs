//! Read-only Git status for the new task overview. Run on a workspace worker.

use std::collections::HashSet;
use std::io::{self, BufRead, BufReader, Read as _, Write as _};
use std::path::Path;
use std::process::{Child, ChildStdout, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context as _, ensure};
use launcher_protocol::git::RepoStatus;

use crate::command_env;

pub(crate) fn git(root: &Path) -> Command {
    let mut command = crate::repo_sync::plain_git();
    command
        .current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["--no-pager", "-c", "core.fsmonitor=false"]);
    command
}

// Stream on a reader thread to avoid truncating large status listings. Both
// commands share the caller's deadline, including time waiting for Git to exit.
pub(crate) fn run<T: Send + 'static>(
    command: &mut Command,
    deadline: Instant,
    consume: impl FnOnce(BufReader<ChildStdout>) -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<(ExitStatus, T)> {
    command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped());
    run_child(command, deadline, Duration::ZERO, |child| {
        let stdout = child.stdout.take().context("git stdout unavailable")?;
        let read = pipe(deadline, move || consume(BufReader::new(stdout)))?;
        read()
    })
}

// Drain every pipe concurrently: Git can fill stderr before reading a long
// update-ref batch. A helper may still own a pipe after Git itself exits.
pub(crate) fn capture(
    command: &mut Command,
    deadline: Instant,
    input: Option<Vec<u8>>,
) -> anyhow::Result<Output> {
    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let grace = Duration::from_millis(150);
    let (status, (stdout, stderr)) = run_child(command, deadline, grace, |child| {
        let stdout = child.stdout.take().context("git stdout unavailable")?;
        let mut stderr = child.stderr.take().context("git stderr unavailable")?;
        let read = pipe(deadline, move || read_metadata(stdout))?;
        let errors = pipe(deadline, move || {
            let mut bytes = Vec::new();
            stderr.by_ref().take(256 * 1024).read_to_end(&mut bytes)?;
            io::copy(&mut stderr, &mut io::sink())?;
            Ok(bytes)
        })?;
        if let Some(input) = input {
            let mut stdin = child.stdin.take().context("git stdin unavailable")?;
            let write = pipe(deadline, move || Ok(stdin.write_all(&input)?))?;
            write()?;
        }
        Ok((read()?, errors()?))
    })?;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

fn pipe<T: Send + 'static>(
    deadline: Instant,
    task: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> io::Result<impl FnOnce() -> anyhow::Result<T>> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new().spawn(move || {
        let _ = tx.send(task());
    })?;
    Ok(move || {
        rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .context("git command timed out")?
    })
}

fn run_child<T>(
    command: &mut Command,
    deadline: Instant,
    _grace: Duration,
    consume: impl FnOnce(&mut Child) -> anyhow::Result<T>,
) -> anyhow::Result<(ExitStatus, T)> {
    ensure!(Instant::now() < deadline, "git command timed out");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    let mut child = command_env::spawn(command)?;
    let result = (|| -> anyhow::Result<_> {
        let output = consume(&mut child)?;
        // EOF usually coincides with exit, but a process may close stdout early.
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            if let Some(status) = child.try_wait()? {
                return Ok((status, output));
            }
            thread::sleep(remaining.min(Duration::from_millis(1)));
        }
        anyhow::bail!("git command timed out")
    })();
    if result.is_err() {
        #[cfg(unix)]
        unsafe {
            // Give Git's signal handlers time to remove its own lockfiles.
            // Do not reap the leader before the final signal: a helper may
            // still own a pipe and the group ID must not be recycled.
            let group = -(child.id() as i32);
            if !_grace.is_zero() && libc::kill(group, libc::SIGTERM) == 0 {
                thread::sleep(_grace);
            }
            libc::kill(group, libc::SIGKILL);
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

/// Bounded stdout for metadata reads. Do not silently use truncated paths.
pub(crate) fn output(
    command: &mut Command,
    deadline: Instant,
) -> anyhow::Result<(ExitStatus, Vec<u8>)> {
    run(command, deadline, read_metadata)
}

fn read_metadata(reader: impl io::Read) -> anyhow::Result<Vec<u8>> {
    const LIMIT: u64 = 16 * 1024 * 1024;
    let mut data = Vec::new();
    reader.take(LIMIT + 1).read_to_end(&mut data)?;
    ensure!(
        data.len() as u64 <= LIMIT,
        "Git metadata exceeds the read limit"
    );
    Ok(data)
}

pub(crate) fn filter_overrides(root: &Path, deadline: Instant) -> anyhow::Result<Vec<String>> {
    // A discovered checkout may configure arbitrary filter programs. Ask
    // only for keys, then override the drivers for this invocation alone.
    let (exit, filters) = run(
        git(root).args([
            "config",
            "--includes",
            "--null",
            "--name-only",
            "--get-regexp",
            r"^filter\..*\.(clean|process|smudge|required)$",
        ]),
        deadline,
        |mut reader| {
            let mut keys = String::new();
            reader.read_to_string(&mut keys)?;
            Ok(keys)
        },
    )?;
    // Exit code 1 denotes no matching names.
    ensure!(matches!(exit.code(), Some(0 | 1)), "git config failed");
    let mut overrides = Vec::new();
    for key in filters.split_terminator('\0') {
        ensure!(!key.contains('='), "unsupported Git filter key");
        let value = if key.ends_with(".required") {
            "false"
        } else {
            ""
        };
        overrides.push(format!("{key}={value}"));
    }
    Ok(overrides)
}

pub(crate) fn read(root: &Path, deadline: Instant) -> anyhow::Result<RepoStatus> {
    let mut command = git(root);
    for setting in filter_overrides(root, deadline)? {
        command.arg("-c").arg(setting);
    }
    command.args([
        "status",
        "--porcelain=v2",
        "--branch",
        "--ahead-behind",
        "--untracked-files=all",
        // Submodule worktrees get their own rows. The parent records
        // changed gitlinks without running status inside submodules.
        "--ignore-submodules=dirty",
        "-z",
        "--",
        ".",
        crate::fs_ext::exclude_write_temps(),
    ]);
    let (exit, status) = run(&mut command, deadline, parse)?;
    ensure!(exit.success(), "git status failed");
    Ok(status)
}

fn parse(mut input: impl BufRead) -> anyhow::Result<RepoStatus> {
    let mut branch = None;
    let mut oid = None;
    let mut upstream = None;
    let mut divergence = None;
    let (mut staged, mut unstaged, mut uncommitted) = (0, 0, 0);
    let mut deleted = HashSet::new();
    let mut record = Vec::new();
    while input.read_until(0, &mut record)? != 0 {
        ensure!(record.pop() == Some(0), "truncated git status");
        match record.as_slice() {
            [b'#', b' ', header @ ..] => {
                let header = String::from_utf8_lossy(header);
                match header.split_once(' ') {
                    Some(("branch.head", name)) => branch = Some(name.to_owned()),
                    Some(("branch.oid", hash)) => {
                        oid = Some(hash.chars().take(7).collect::<String>())
                    }
                    Some(("branch.upstream", name)) => upstream = Some(name.to_owned()),
                    Some(("branch.ab", counts)) => {
                        divergence = counts
                            .strip_prefix('+')
                            .and_then(|text| text.split_once(" -"))
                            .and_then(|(ahead, behind)| {
                                Some((ahead.parse().ok()?, behind.parse().ok()?))
                            });
                    }
                    _ => {}
                }
            }
            [kind @ (b'1' | b'2'), b' ', index, worktree, ..] => {
                staged += usize::from(*index != b'.');
                unstaged += usize::from(*worktree != b'.');
                uncommitted += 1;
                if *kind == b'2' {
                    // A rename/copy has a second NUL-delimited source path.
                    ensure!(input.skip_until(0)? > 0, "missing original path");
                } else if *index == b'D' {
                    // A staged deletion followed by an untracked replacement
                    // at the same path is two records for a single file.
                    if let Some(path) = record.splitn(9, |byte| *byte == b' ').nth(8) {
                        deleted.insert(path.to_vec());
                    }
                }
            }
            // With --untracked-files=all, a directory record is an embedded
            // checkout. Its files belong to that checkout's own status row.
            [b'?', b' ', path @ ..] if !path.ends_with(b"/") => {
                unstaged += 1;
                uncommitted += usize::from(!deleted.contains(path));
            }
            [b'u', b' ', ..] => {
                // An unresolved conflict has no staged resolution.
                unstaged += 1;
                uncommitted += 1;
            }
            _ => {}
        }
        record.clear();
    }
    let mut branch = branch.context("missing Git branch header")?;
    if branch == "(detached)" {
        branch = format!("HEAD · {}", oid.context("missing detached HEAD")?);
    }
    Ok(RepoStatus {
        branch,
        upstream,
        divergence,
        staged,
        unstaged,
        uncommitted,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn skips_git_entirely_after_the_scan_deadline() {
        let error = read(Path::new("not-a-workspace"), Instant::now()).unwrap_err();
        assert_eq!(error.to_string(), "git command timed out");
    }

    #[cfg(unix)]
    #[test]
    fn stops_stalled_commands_even_if_stdout_is_already_closed() {
        for script in ["exec sleep 5", "exec sleep 5 >/dev/null"] {
            let start = Instant::now();
            let error = run(
                Command::new("sh").args(["-c", script]),
                start + Duration::from_millis(150),
                |mut reader| Ok(std::io::copy(&mut reader, &mut std::io::sink())?),
            )
            .unwrap_err();
            assert_eq!(error.to_string(), "git command timed out");
            assert!(start.elapsed() < Duration::from_secs(3));
        }
    }

    #[cfg(unix)]
    #[test]
    fn capture_deadline_covers_inherited_pipes_and_a_stalled_writer() {
        for (script, input) in [
            ("sleep 8 2>/dev/null & exit 0", None),
            ("sleep 8 >/dev/null & exit 0", None),
            (
                "trap '' TERM; exec sleep 8 >/dev/null 2>&1",
                Some(vec![0; 1024 * 1024]),
            ),
        ] {
            let start = Instant::now();
            let error = capture(
                Command::new("sh").args(["-c", script]),
                start + Duration::from_millis(200),
                input,
            )
            .unwrap_err();
            assert_eq!(error.to_string(), "git command timed out");
            assert!(start.elapsed() < Duration::from_secs(3));
        }
    }

    #[cfg(unix)]
    #[test]
    fn capture_drains_diagnostics_while_sending_a_large_batch() {
        let input = vec![b'x'; 2 * 1024 * 1024];
        let output = capture(
            Command::new("sh").args(["-c", "dd if=/dev/zero bs=65536 count=20 >&2; cat"]),
            Instant::now() + Duration::from_secs(5),
            Some(input.clone()),
        )
        .unwrap();
        assert!(output.status.success());
        assert!(output.stdout == input);
        assert_eq!(output.stderr.len(), 256 * 1024);
    }

    #[test]
    fn separates_upstream_divergence_from_missing_or_unavailable_upstream() {
        let mut output = b"# branch.head topic/fix\0# branch.upstream origin/topic/fix\0".to_vec();
        let missing = parse(&output[..]).unwrap();
        assert_eq!(missing.upstream.as_deref(), Some("origin/topic/fix"));
        assert_eq!(missing.divergence, None);
        output.extend_from_slice(b"# branch.ab +12 -3\0");
        let known = parse(&output[..]).unwrap();
        assert_eq!(known.branch, "topic/fix");
        assert_eq!(known.divergence, Some((12, 3)));
        let detached = parse(&b"# branch.oid a43d9274abc\0# branch.head (detached)\0"[..]).unwrap();
        assert_eq!(detached.branch, "HEAD · a43d927");
        assert_eq!(detached.upstream, None);
        assert_eq!(detached.divergence, None);
    }

    #[test]
    fn counts_partial_staging_renames_conflicts_and_non_utf8_paths_once() {
        let output = b"# branch.head main\0\
            1 MM N... 100644 100644 100644 000 111 partial\0\
            2 R. N... 100644 100644 100644 000 000 R100 new\0? old\nname\0\
            1 D. N... 100644 000000 000000 000 000 recreated file\0\
            u UU N... conflict\0? recreated file\0? new\xfffile\0? nested/\0! ignored\0";
        let status = parse(&output[..]).unwrap();
        assert_eq!(status.uncommitted, 5);
        assert_eq!(status.staged, 3);
        assert_eq!(status.unstaged, 4);
    }

    #[test]
    fn reads_unborn_checkout_without_running_custom_filters_or_refreshing_the_index() {
        let root = std::env::temp_dir().join(format!("launcher-status-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join("nested")).unwrap();
        let run = |args: &[&str]| {
            let output = command_env::output(git(&root).args(args)).unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        run(&["init", "-b", "main"]);
        let file = root.join("tracked");
        fs::write(&file, "first").unwrap();
        run(&["add", "-f", "tracked"]);
        fs::write(root.join(".git/info/attributes"), "tracked filter=custom\n").unwrap();
        run(&[
            "config",
            "filter.custom.clean",
            "echo invoked > invoked; cat",
        ]);
        run(&["config", "filter.custom.required", "true"]);
        fs::write(&file, "other").unwrap();
        fs::write(root.join("nested/one"), "1").unwrap();
        fs::write(root.join("nested/two"), "2").unwrap();
        let index = root.join(".git/index");
        let before = fs::read(&index).unwrap();
        let status = read(&root, Instant::now() + Duration::from_secs(15)).unwrap();
        assert_eq!(status.branch, "main");
        assert_eq!(status.divergence, None);
        assert!(!root.join("invoked").exists());
        assert_eq!(fs::read(index).unwrap(), before);
        assert_eq!(status.uncommitted, 3);
        assert_eq!(status.staged, 1);
        assert_eq!(status.unstaged, 3);
        fs::remove_dir_all(root).unwrap();
    }
}
