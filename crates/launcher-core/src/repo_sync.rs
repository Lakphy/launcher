//! Explicit repository actions. No discovery query calls these commands.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};

use crate::command_env::{self, CapturedOutput};

// Leave enough headroom for the client's 120-second request timeout.
const BUDGET: Duration = Duration::from_secs(90);
const UNAVAILABLE: &str = "Git repository unavailable";
const TIMEOUT: &str = "Git operation timed out";

pub(crate) struct Checkout<'a> {
    root: &'a Path,
    deadline: Instant,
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
                && root
                    .join(".git")
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file() || m.is_dir()),
            UNAVAILABLE
        );
        // Let Git apply its normal ownership and worktree checks first. An
        // empty prefix confirms the current directory really is the root.
        let probe = checkout.capture(["rev-parse", "--is-inside-work-tree", "--show-prefix"])?;
        ensure!(
            probe.status.success() && probe.stdout.trim_ascii() == b"true",
            UNAVAILABLE
        );
        Ok(checkout)
    }

    /// Pin every operation after validation so a disappearing child checkout
    /// cannot cause a mutation of the enclosing repository.
    pub(crate) fn run(&self, args: &[&str]) -> Result<CapturedOutput> {
        self.capture(
            ["--git-dir=.git", "--work-tree=."]
                .into_iter()
                .chain(args.iter().copied()),
        )
    }

    fn capture<'b>(&self, args: impl IntoIterator<Item = &'b str>) -> Result<CapturedOutput> {
        let mut command = command_env::command("git");
        command
            .current_dir(self.root)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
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
            ])
            .args(args);
        let remaining = self
            .deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| anyhow::anyhow!(TIMEOUT))?;
        command_env::run_capture(&mut command, remaining).map_err(|_| {
            anyhow::anyhow!(if Instant::now() >= self.deadline {
                TIMEOUT
            } else {
                UNAVAILABLE
            })
        })
    }
}

pub(crate) fn fetch(root: &Path) -> Result<()> {
    let checkout = Checkout::open(root)?;
    let output = checkout.run(&["fetch", "--no-recurse-submodules"])?;
    // Git's stderr may contain credential-bearing URLs. Only return fixed
    // messages to the RPC client, even when a remote helper fails.
    ensure!(output.status.success(), "Git fetch failed");
    Ok(())
}

pub(crate) fn pull(root: &Path) -> Result<()> {
    let checkout = Checkout::open(root)?;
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
    }
}
