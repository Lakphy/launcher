//! Explicit repository actions. No discovery query calls these commands.

use std::collections::HashSet;
use std::io::BufRead as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use parking_lot::Mutex;

use crate::command_env::{self, CapturedOutput};

// Leave enough headroom for the client's 120-second request timeout.
const BUDGET: Duration = Duration::from_secs(90);
const UNAVAILABLE: &str = "Git repository unavailable";
const TIMEOUT: &str = "Git operation timed out";

// Git's index.lock only protects a single subprocess. Keep one permit across
// the entire RPC, including validation, commit hooks and the subsequent push.
// Linked worktrees share refs and configuration, so use their common Git dir.
static WRITERS: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);

pub(crate) struct WriteGuard(PathBuf);

impl Drop for WriteGuard {
    fn drop(&mut self) {
        WRITERS.lock().remove(&self.0);
    }
}

fn clean_git(mut command: Command) -> Command {
    // A daemon launched from a Git hook may inherit checkout-specific state.
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_QUARANTINE_PATH",
        "GIT_SHALLOW_FILE",
        "GIT_NAMESPACE",
        "GIT_PREFIX",
        "GIT_LITERAL_PATHSPECS",
        "GIT_GLOB_PATHSPECS",
        "GIT_NOGLOB_PATHSPECS",
        "GIT_ICASE_PATHSPECS",
    ] {
        command.env_remove(key);
    }
    command
}

pub(crate) fn plain_git() -> Command {
    clean_git(command_env::plain_command("git"))
}

pub(crate) fn root(cwd: &Path) -> Result<PathBuf> {
    let (exit, stdout) = crate::repo_status::output(
        crate::repo_status::git(cwd).args(["rev-parse", "--show-toplevel"]),
        Instant::now() + Duration::from_secs(5),
    )?;
    ensure!(exit.success(), UNAVAILABLE);
    let path = String::from_utf8(stdout)?;
    Ok(std::fs::canonicalize(
        path.strip_suffix('\n').unwrap_or(&path),
    )?)
}

pub(crate) struct Checkout<'a> {
    pub(crate) root: &'a Path,
    pub(crate) deadline: Instant,
}

impl<'a> Checkout<'a> {
    pub(crate) fn open(root: &'a Path) -> Result<Self> {
        let checkout = Self {
            root,
            deadline: Instant::now() + BUDGET,
        };
        // Both regular checkouts and worktrees with a gitfile are valid.
        // Refuse a missing, symlinked, or malformed marker rather than
        // letting Git silently discover and operate on the parent.
        ensure!(
            root.is_absolute()
                && root.symlink_metadata().is_ok_and(|m| m.is_dir())
                && root
                    .join(".git")
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file() || m.is_dir()),
            UNAVAILABLE
        );
        // Let Git apply its normal ownership and worktree checks first. An
        // empty prefix confirms the current directory really is the root.
        let probe = checkout.capture(
            checkout
                .git()
                .args(["rev-parse", "--is-inside-work-tree", "--show-prefix"]),
            None,
        )?;
        ensure!(
            probe.status.success() && probe.stdout.trim_ascii() == b"true",
            UNAVAILABLE
        );
        Ok(checkout)
    }

    pub(crate) fn begin_write(&self) -> Result<WriteGuard> {
        let common = self.run(&["rev-parse", "--git-common-dir"])?;
        ensure!(common.status.success(), UNAVAILABLE);
        let path = String::from_utf8(common.stdout)?;
        let key = self
            .root
            .join(path.strip_suffix('\n').unwrap_or(&path))
            .canonicalize()?;
        ensure!(
            WRITERS.lock().insert(key.clone()),
            "Git operation already in progress"
        );
        Ok(WriteGuard(key))
    }

    /// Pin every operation after validation so a disappearing child checkout
    /// cannot cause a mutation of the enclosing repository.
    pub(crate) fn run(&self, args: &[&str]) -> Result<CapturedOutput> {
        self.capture(self.command().args(args), None)
    }

    pub(crate) fn command(&self) -> Command {
        let mut command = self.git();
        // Keep the validated root as the process cwd. Git for Windows cannot
        // reliably parse canonical Win32 verbatim paths as Git arguments.
        // An explicit .git still prevents discovery of a parent checkout.
        command.args(["--git-dir=.git", "--work-tree=."]);
        command
    }

    pub(crate) fn add_changes(&self, scope: &str) -> Result<()> {
        let paths = add_pathspecs(&mut self.command(), scope, self.deadline)?;
        let output = self.capture(self.command().args(ADD_ARGS), Some(paths))?;
        ensure!(output.status.success(), "could not stage workspace changes");
        Ok(())
    }

    fn git(&self) -> Command {
        let mut command = clean_git(command_env::command("git"));
        command
            .current_dir(self.root)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_EDITOR", "true")
            .env("GIT_ASKPASS", "")
            .env("SSH_ASKPASS_REQUIRE", "never")
            .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes")
            .env("GCM_INTERACTIVE", "never")
            .env("LC_ALL", "C")
            .args([
                "-c",
                "credential.interactive=false",
                "-c",
                "core.fsmonitor=false",
            ]);
        command
    }

    pub(crate) fn capture(
        &self,
        command: &mut Command,
        input: Option<Vec<u8>>,
    ) -> Result<CapturedOutput> {
        let remaining = self
            .deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| anyhow::anyhow!(TIMEOUT))?;
        command_env::run_capture_with_input(command, remaining, input).map_err(|_| {
            anyhow::anyhow!(if Instant::now() >= self.deadline {
                TIMEOUT
            } else {
                UNAVAILABLE
            })
        })
    }
}

pub(crate) const ADD_ARGS: [&str; 4] =
    ["add", "-A", "--pathspec-from-file=-", "--pathspec-file-nul"];

/// Exclude independent child repositories from both the review's temporary
/// index and an explicit "include unstaged" commit. Tracked gitlinks remain.
pub(crate) fn add_pathspecs(
    command: &mut Command,
    scope: &str,
    deadline: Instant,
) -> Result<Vec<u8>> {
    let mut paths = scope.as_bytes().to_vec();
    paths.push(0);
    paths.extend_from_slice(crate::fs_ext::exclude_write_temps().as_bytes());
    paths.push(0);
    let (exit, paths) = crate::repo_status::run(
        command.args([
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            scope,
        ]),
        deadline,
        move |mut input| {
            let mut name = Vec::new();
            while input.read_until(0, &mut name)? != 0 {
                if let Some(directory) = name.strip_suffix(b"/\0") {
                    paths.extend_from_slice(b":(exclude,literal)");
                    paths.extend_from_slice(directory);
                    paths.push(0);
                }
                name.clear();
            }
            Ok(paths)
        },
    )?;
    ensure!(exit.success(), "could not list untracked files for review");
    Ok(paths)
}

pub(crate) fn fetch(root: &Path) -> Result<()> {
    let checkout = Checkout::open(root)?;
    let _write = checkout.begin_write()?;
    let output = checkout.run(&["fetch", "--no-recurse-submodules"])?;
    // Git's stderr may contain credential-bearing URLs. Only return fixed
    // messages to the RPC client, even when a remote helper fails.
    ensure!(output.status.success(), "Git fetch failed");
    Ok(())
}

pub(crate) fn pull(root: &Path) -> Result<()> {
    let checkout = Checkout::open(root)?;
    let _write = checkout.begin_write()?;
    let upstream = checkout.run(&["rev-parse", "--symbolic-full-name", "@{upstream}"])?;
    ensure!(
        upstream.status.success() && upstream.stdout.starts_with(b"refs/remotes/"),
        "Git pull requires a remote upstream"
    );
    let status = checkout.run(&[
        "status",
        "--porcelain=v1",
        "-z",
        "--untracked-files=normal",
        "--ignore-submodules=none",
    ])?;
    ensure!(status.status.success(), UNAVAILABLE);
    ensure!(
        status.stdout.is_empty(),
        "Git pull requires a clean working tree"
    );
    let result = checkout.run(&[
        "pull",
        "--ff-only",
        "--no-rebase",
        "--no-squash",
        "--no-autostash",
        "--no-recurse-submodules",
    ])?;
    if !result.status.success() {
        let reason = String::from_utf8_lossy(&result.stderr);
        if reason.contains("Not possible to fast-forward") || reason.contains("diverging branches")
        {
            anyhow::bail!("Git pull cannot fast-forward");
        }
        anyhow::bail!("Git pull failed");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::{WorkspaceOperation, WorkspaceResult, execute};
    use std::fs;
    use std::path::PathBuf;

    fn git(cwd: &Path, args: &[&str]) -> String {
        let out = command_env::output(
            command_env::plain_command("git")
                .current_dir(cwd)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", cwd.join("no-global-config"))
                .env("GIT_ALLOW_PROTOCOL", "file")
                .args([
                    "-c",
                    "user.name=Launcher",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .args(args),
        )
        .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    struct Fixture {
        root: PathBuf,
        remote: PathBuf,
        checkout: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("launcher-sync-{}", uuid::Uuid::new_v4()));
            let remote = root.join("source");
            let checkout = root.join("nested");
            fs::create_dir_all(&remote).unwrap();
            git(&root, &["init", "-b", "parent"]);
            git(&remote, &["init", "-b", "main"]);
            git(&remote, &["commit", "--allow-empty", "-m", "initial"]);
            // A nested working tree using a gitfile, not a .git directory.
            git(
                &root,
                &["clone", "--separate-git-dir=metadata", "source", "nested"],
            );
            fs::write(remote.join("update.txt"), "updated").unwrap();
            git(&remote, &["add", "update.txt"]);
            git(&remote, &["commit", "-m", "update"]);
            Self {
                root,
                remote,
                checkout,
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn fetch_only_updates_tracking_refs_and_pull_fast_forwards_the_selected_checkout() {
        let fixture = Fixture::new();
        let cwd = &fixture.checkout;
        let old = git(cwd, &["rev-parse", "HEAD"]);
        let new = git(&fixture.remote, &["rev-parse", "HEAD"]);
        assert_ne!(old, new);
        assert!(matches!(
            execute(WorkspaceOperation::Fetch { cwd: cwd.clone() }),
            Ok(WorkspaceResult::Ack)
        ));
        assert_eq!(git(cwd, &["rev-parse", "@{upstream}"]), new);
        assert_eq!(git(cwd, &["rev-parse", "HEAD"]), old);
        assert!(!cwd.join("update.txt").exists());

        git(cwd, &["config", "pull.ff", "false"]);
        git(cwd, &["config", "pull.squash", "true"]);
        assert!(matches!(
            execute(WorkspaceOperation::Pull { cwd: cwd.clone() }),
            Ok(WorkspaceResult::Ack)
        ));
        assert_eq!(git(cwd, &["rev-parse", "HEAD"]), new);
        assert_eq!(
            fs::read_to_string(cwd.join("update.txt")).unwrap(),
            "updated"
        );
        assert_eq!(git(&fixture.root, &["branch", "--show-current"]), "parent");
        assert!(!fixture.root.join("update.txt").exists());
    }

    #[test]
    fn pull_rejects_local_changes_divergence_and_detached_head() {
        let fixture = Fixture::new();
        let cwd = &fixture.checkout;
        let local = cwd.join("local.txt");
        fs::write(&local, "preserve").unwrap();
        git(cwd, &["config", "pull.rebase", "true"]);
        git(cwd, &["config", "rebase.autostash", "true"]);
        assert_eq!(
            pull(cwd).unwrap_err().to_string(),
            "Git pull requires a clean working tree"
        );
        git(cwd, &["add", "local.txt"]);
        assert_eq!(
            pull(cwd).unwrap_err().to_string(),
            "Git pull requires a clean working tree"
        );
        git(cwd, &["commit", "-m", "local"]);
        let old = git(cwd, &["rev-parse", "HEAD"]);
        assert_eq!(
            pull(cwd).unwrap_err().to_string(),
            "Git pull cannot fast-forward"
        );
        assert_eq!(git(cwd, &["rev-parse", "HEAD"]), old);
        assert_eq!(fs::read_to_string(local).unwrap(), "preserve");
        assert!(!cwd.join("update.txt").exists());
        git(cwd, &["checkout", "--detach"]);
        assert_eq!(
            pull(cwd).unwrap_err().to_string(),
            "Git pull requires a remote upstream"
        );
    }

    #[test]
    fn a_writer_excludes_other_clients_until_release_without_blocking_another_checkout() {
        let fixture = Fixture::new();
        let cwd = &fixture.checkout;
        let guard = Checkout::open(cwd).unwrap().begin_write().unwrap();
        let subdir = cwd.join("sub");
        fs::create_dir(&subdir).unwrap();
        fs::write(subdir.join("change"), "unstaged").unwrap();
        for action in [
            WorkspaceOperation::CheckoutBranch {
                cwd: subdir.clone(),
                repository: None,
                branch: "new".into(),
                create: true,
            },
            WorkspaceOperation::SetReviewFileStaged {
                cwd: fixture.root.clone(),
                repository: cwd.clone(),
                relative_path: "sub/change".into(),
                staged: true,
            },
            WorkspaceOperation::DiscardReviewFile {
                cwd: fixture.root.clone(),
                repository: cwd.clone(),
                relative_path: "sub/change".into(),
                scope: launcher_protocol::DiscardScope::All,
            },
            WorkspaceOperation::DiscardRepositoryChanges {
                cwd: fixture.root.clone(),
                repository: cwd.clone(),
                scope: launcher_protocol::DiscardScope::All,
            },
            WorkspaceOperation::Commit {
                cwd: subdir.clone(),
                message: "busy".into(),
                include_unstaged: true,
                push: false,
                expected_revision: None,
            },
            WorkspaceOperation::ReviewPush {
                cwd: fixture.root.clone(),
                repository: cwd.clone(),
                expected_revision: None,
            },
            WorkspaceOperation::Pull { cwd: cwd.clone() },
            WorkspaceOperation::Fetch { cwd: cwd.clone() },
        ] {
            assert_eq!(
                execute(action).unwrap_err().to_string(),
                "Git operation already in progress"
            );
        }
        assert!(git(cwd, &["diff", "--cached", "--name-only"]).is_empty());
        assert!(
            Checkout::open(&fixture.remote)
                .unwrap()
                .begin_write()
                .is_ok()
        );
        drop(guard);
        assert!(
            execute(WorkspaceOperation::CheckoutBranch {
                cwd: subdir,
                repository: None,
                branch: "new".into(),
                create: true,
            })
            .is_ok()
        );
    }

    #[test]
    fn missing_checkout_does_not_target_parent_or_echo_remote_details() {
        let fixture = Fixture::new();
        let cwd = &fixture.checkout;
        git(
            cwd,
            &["remote", "set-url", "origin", "./private-missing-remote"],
        );
        assert_eq!(fetch(cwd).unwrap_err().to_string(), "Git fetch failed");
        let stale = cwd.join("former-repository");
        fs::create_dir(&stale).unwrap();
        for action in [fetch, pull] {
            assert_eq!(action(&stale).unwrap_err().to_string(), UNAVAILABLE);
        }
        #[cfg(unix)]
        {
            let replaced = fixture.root.join("replaced");
            std::os::unix::fs::symlink(cwd, &replaced).unwrap();
            for action in [fetch, pull] {
                assert_eq!(action(&replaced).unwrap_err().to_string(), UNAVAILABLE);
            }
        }
        // The child can disappear after validation and locking, too.
        let canonical = cwd.canonicalize().unwrap();
        let checkout = Checkout::open(&canonical).unwrap();
        let _guard = checkout.begin_write().unwrap();
        fs::write(cwd.join("local.txt"), "child only").unwrap();
        fs::remove_file(cwd.join(".git")).unwrap();
        let result = checkout.run(&["add", "--", "local.txt"]).unwrap();
        assert!(!result.status.success());
        assert!(git(&fixture.root, &["ls-files"]).is_empty());
    }
}
