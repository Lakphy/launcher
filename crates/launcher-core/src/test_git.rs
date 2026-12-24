//! Portable Git test helpers for `launcher-core`.
//!
//! Windows CI runners default to `core.autocrlf=true` in their system Git
//! config, and developer machines may set `commit.gpgsign=true` or custom
//! hooks globally. Production code intentionally reads the repository's real
//! Git configuration, so every test repository writes local `.git/config`
//! overrides via [`init_repo`] / [`configure_repo`] to keep both setup
//! commands and the code under test deterministic across platforms.

use std::path::Path;
use std::process::Command;

use crate::command_env;
use crate::repo_sync;

const NULL_CONFIG: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

/// Builds an isolated Git command for test setup and assertions.
pub(crate) fn git_command(cwd: &Path) -> Command {
    let mut command = repo_sync::plain_git();
    command
        .current_dir(cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", NULL_CONFIG)
        .env("GIT_ALLOW_PROTOCOL", "file")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "-c",
            "user.name=Launcher Tests",
            "-c",
            "user.email=launcher@example.com",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "tag.gpgsign=false",
            "-c",
            "core.autocrlf=false",
        ]);
    command
}

/// Runs a Git command in `cwd`, panicking with stderr on failure, and returns
/// trimmed UTF-8 stdout.
pub(crate) fn run(cwd: &Path, args: &[&str]) -> String {
    let output = command_env::output(git_command(cwd).args(args)).unwrap();
    assert!(
        output.status.success(),
        "git {:?} failed in {}: {}",
        args,
        cwd.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .trim_end()
        .to_owned()
}

/// Writes deterministic local config into a test repository so production Git
/// commands (which read system/global config) behave identically on Windows,
/// macOS, and Linux.
pub(crate) fn configure_repo(root: &Path) {
    for (key, value) in [
        ("core.autocrlf", "false"),
        ("commit.gpgsign", "false"),
        ("tag.gpgsign", "false"),
        ("user.name", "Launcher Tests"),
        ("user.email", "launcher@example.com"),
    ] {
        run(root, &["config", key, value]);
    }
}

/// Initializes a test Git repository on `branch` with portable local config.
pub(crate) fn init_repo(root: &Path, branch: &str) {
    run(root, &["init", "-b", branch]);
    configure_repo(root);
}

/// Initializes a bare test Git repository under `parent/name`.
pub(crate) fn init_bare_repo(parent: &Path, name: &str, branch: Option<&str>) {
    match branch {
        Some(branch) => {
            run(parent, &["init", "--bare", "-b", branch, name]);
        }
        None => {
            run(parent, &["init", "--bare", name]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use uuid::Uuid;

    #[test]
    fn init_repo_overrides_autocrlf_and_gpgsign_for_production_commands() {
        let root = std::env::temp_dir().join(format!("launcher-test-git-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        init_repo(&root, "main");

        // Simulate a Windows runner whose global/system gitconfig forces CRLF
        // and a developer machine whose global config enables commit signing.
        let hostile_global = root.join("hostile.gitconfig");
        fs::write(
            &hostile_global,
            "[core]\n\tautocrlf = true\n[commit]\n\tgpgsign = true\n",
        )
        .unwrap();

        fs::write(root.join("sample.txt"), "staged\n").unwrap();
        run(&root, &["add", "sample.txt"]);
        fs::write(root.join("sample.txt"), "staged\nunstaged\n").unwrap();

        let output = crate::command_env::output(
            repo_sync::plain_git()
                .current_dir(&root)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", &hostile_global)
                .args(["checkout", "--force", "--", "sample.txt"]),
        )
        .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read_to_string(root.join("sample.txt")).unwrap(),
            "staged\n"
        );
        fs::remove_dir_all(root).unwrap();
    }
}
