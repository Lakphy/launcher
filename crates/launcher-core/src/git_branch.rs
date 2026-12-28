//! Daemon-owned Git branch discovery and checkout operations.
//!
//! Every function in this module performs process I/O. Callers must run them
//! from the background executor; render paths consume only the cached
//! [`BranchSnapshot`] values they return.

use crate::repo_status::{self, git};
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
const INSPECT_BUDGET: Duration = Duration::from_secs(6);

#[cfg(unix)]
use std::ffi::OsString;
#[cfg(unix)]
use std::os::unix::ffi::OsStringExt as _;

use anyhow::{Context as _, bail};
const MAX_UNTRACKED_FILES: usize = 2_048;
const MAX_UNTRACKED_FILE_BYTES: u64 = 8 * 1_024 * 1_024;
const MAX_UNTRACKED_TOTAL_BYTES: u64 = 32 * 1_024 * 1_024;
const BINARY_PROBE_BYTES: usize = 8_000;

pub use launcher_protocol::git::{BranchEntry, BranchSnapshot};

/// Inspect local branches and which worktree, if any, currently owns each.
/// `Ok(None)` means `cwd` is not inside a Git repository.
pub fn inspect(cwd: &Path) -> anyhow::Result<Option<BranchSnapshot>> {
    inspect_until(cwd, Instant::now() + INSPECT_BUDGET)
}

pub(crate) fn inspect_until(
    cwd: &Path,
    deadline: Instant,
) -> anyhow::Result<Option<BranchSnapshot>> {
    let deadline = deadline.min(Instant::now() + INSPECT_BUDGET);
    let (status, stdout) =
        repo_status::output(git(cwd).args(["rev-parse", "--show-toplevel"]), deadline)?;
    if !status.success() {
        // A client can clear a saved worktree plan on Ok(None). Do not
        // redirect an isolated task into a checkout Git refused to read.
        if let Some(root) = crate::repo_discovery::enclosing_checkout(cwd) {
            anyhow::bail!("could not inspect the Git repository at {}", root.display());
        }
        return Ok(None);
    }
    let repository = PathBuf::from(String::from_utf8_lossy(&stdout).trim().to_owned());
    let repository = fs::canonicalize(&repository).unwrap_or(repository);

    let current = optional_stdout(cwd, deadline, &["branch", "--show-current"])?
        .filter(|branch| !branch.is_empty());
    let detached_head = if current.is_none() {
        Some(git_stdout(
            cwd,
            deadline,
            &["rev-parse", "--short", "HEAD"],
        )?)
        .filter(|head| !head.is_empty())
    } else {
        None
    };

    // `%(worktreepath)` is empty for an available branch and points at the
    // owning checkout otherwise. A NUL separates each field so paths and
    // author names containing spaces need no shell-style decoding.
    let refs = git_stdout(
        cwd,
        deadline,
        &[
            "for-each-ref",
            "--format=%(refname:short)%00%(worktreepath)%00%(objectname)%00%(committerdate:unix)%00%(authorname)",
            "refs/heads",
        ],
    )?;
    let mut branches = refs
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\0');
            let name = fields.next()?;
            let worktree_path = fields.next()?;
            if name.is_empty() {
                return None;
            }
            let object_name = fields.next().unwrap_or("");
            let commit_id = (!object_name.is_empty())
                .then(|| object_name.chars().take(6).collect::<String>())
                .filter(|id| !id.is_empty());
            let updated_at = fields
                .next()
                .and_then(|value| value.trim().parse::<i64>().ok());
            let author = fields
                .next()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            let checked_out_elsewhere = if worktree_path.is_empty() {
                false
            } else {
                let worktree_path = PathBuf::from(worktree_path);
                let worktree_path = fs::canonicalize(&worktree_path).unwrap_or(worktree_path);
                worktree_path != repository
            };
            Some(BranchEntry {
                name: name.to_owned(),
                checked_out_elsewhere,
                commit_id,
                updated_at,
                author,
            })
        })
        .collect::<Vec<_>>();

    branches.sort_by(|left, right| {
        let left_current = current.as_deref() == Some(left.name.as_str());
        let right_current = current.as_deref() == Some(right.name.as_str());
        right_current
            .cmp(&left_current)
            .then_with(|| right.updated_at.cmp(&left.updated_at))
            .then_with(|| left.name.cmp(&right.name))
    });

    let remote_default = optional_stdout(
        cwd,
        deadline,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    )?;
    let default_branch = remote_default
        .as_deref()
        .and_then(|branch| branch.strip_prefix("origin/"))
        .filter(|branch| branches.iter().any(|entry| entry.name == *branch))
        .map(str::to_owned)
        .or_else(|| current.clone());
    let (additions, deletions) = worktree_line_counts(&repository, deadline)?;

    Ok(Some(BranchSnapshot {
        repository,
        current,
        detached_head,
        default_branch,
        branches,
        additions,
        deletions,
    }))
}

fn worktree_line_counts(cwd: &Path, deadline: Instant) -> anyhow::Result<(u64, u64)> {
    // Background branch labels should never start a project filter or fetch.
    let mut diff = git(cwd);
    for setting in repo_status::filter_overrides(cwd, deadline)? {
        diff.arg("-c").arg(setting);
    }
    let (exit, stats) = repo_status::output(
        diff.args([
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--numstat",
            "HEAD",
            "--",
        ]),
        deadline,
    )?;
    // A freshly initialized repository has no HEAD yet.
    let tracked = if exit.success() {
        numstat_line_counts(&stats)
    } else {
        (0, 0)
    };
    Ok((
        tracked.0.saturating_add(untracked_until(cwd, deadline)),
        tracked.1,
    ))
}

pub(crate) fn numstat_line_counts(output: &[u8]) -> (u64, u64) {
    String::from_utf8_lossy(output)
        .lines()
        .fold((0, 0), |(additions, deletions), line| {
            let mut fields = line.splitn(3, '\t');
            let added = fields.next().and_then(|value| value.parse::<u64>().ok());
            let deleted = fields.next().and_then(|value| value.parse::<u64>().ok());
            match (added, deleted) {
                (Some(added), Some(deleted)) => (
                    additions.saturating_add(added),
                    deletions.saturating_add(deleted),
                ),
                // Binary files are reported as `-\t-` and have no line count.
                _ => (additions, deletions),
            }
        })
}

/// `git diff --numstat` deliberately omits untracked files. Count their text
/// lines as additions so the compact status agrees with the Uncommitted review
/// source that opens when it is clicked. Bounds keep generated trees from
/// turning a background metadata refresh into unbounded work.
pub(crate) fn untracked_line_additions(repository: &Path) -> u64 {
    untracked_until(repository, Instant::now() + INSPECT_BUDGET)
}

fn untracked_until(repository: &Path, deadline: Instant) -> u64 {
    let Ok((exit, stdout)) = repo_status::output(
        git(repository).args([
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            ".",
            crate::fs_ext::exclude_write_temps(),
        ]),
        deadline,
    ) else {
        return 0;
    };
    if !exit.success() {
        return 0;
    }

    untracked_paths_line_additions(
        repository,
        stdout
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty()),
        deadline,
    )
}

pub(crate) fn untracked_paths_line_additions<'a>(
    repository: &Path,
    paths: impl IntoIterator<Item = &'a [u8]>,
    deadline: Instant,
) -> u64 {
    let mut remaining_bytes = MAX_UNTRACKED_TOTAL_BYTES;
    let mut additions = 0_u64;
    for path in paths.into_iter().take(MAX_UNTRACKED_FILES) {
        if remaining_bytes == 0 || Instant::now() >= deadline {
            break;
        }
        let path = repository.join(path_from_git_bytes(path));
        let (lines, bytes_read) =
            untracked_text_line_count(&path, remaining_bytes.min(MAX_UNTRACKED_FILE_BYTES));
        additions = additions.saturating_add(lines);
        remaining_bytes = remaining_bytes.saturating_sub(bytes_read);
    }
    additions
}

fn untracked_text_line_count(path: &Path, maximum_bytes: u64) -> (u64, u64) {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return (0, 0);
    };
    if metadata.file_type().is_symlink() {
        return (1, 0);
    }
    if !metadata.is_file() || metadata.len() > maximum_bytes {
        return (0, 0);
    }

    let Ok(file) = fs::File::open(path) else {
        return (0, 0);
    };
    let mut content = Vec::with_capacity(metadata.len() as usize);
    if file
        .take(maximum_bytes.saturating_add(1))
        .read_to_end(&mut content)
        .is_err()
    {
        return (0, 0);
    }
    let bytes_read = content.len() as u64;
    if bytes_read > maximum_bytes || content[..content.len().min(BINARY_PROBE_BYTES)].contains(&0) {
        return (0, bytes_read);
    }
    if content.is_empty() {
        return (0, 0);
    }
    let newline_count = content.iter().filter(|byte| **byte == b'\n').count() as u64;
    let trailing_line = u64::from(content.last() != Some(&b'\n'));
    (newline_count.saturating_add(trailing_line), bytes_read)
}

#[cfg(unix)]
fn path_from_git_bytes(path: &[u8]) -> PathBuf {
    PathBuf::from(OsString::from_vec(path.to_vec()))
}

#[cfg(not(unix))]
fn path_from_git_bytes(path: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(path).into_owned())
}

pub fn checkout(cwd: &Path, branch: &str) -> anyhow::Result<BranchSnapshot> {
    switch(&crate::repo_sync::root(cwd)?, branch, false)
}

pub fn create_and_checkout(cwd: &Path, branch: &str) -> anyhow::Result<BranchSnapshot> {
    switch(&crate::repo_sync::root(cwd)?, branch, true)
}

pub(crate) fn switch(root: &Path, branch: &str, create: bool) -> anyhow::Result<BranchSnapshot> {
    let checkout = crate::repo_sync::Checkout::open(root)?;
    let _write = checkout.begin_write()?;
    let branch = branch.trim();
    if branch.is_empty() {
        bail!("enter a branch name");
    }
    if branch.starts_with('-')
        || !checkout
            .run(&["check-ref-format", &format!("refs/heads/{branch}")])?
            .status
            .success()
    {
        bail!("invalid branch name");
    }
    let output = if create {
        checkout.run(&["switch", "-c", branch])?
    } else {
        checkout.run(&["switch", "--", branch])?
    };
    if !output.status.success() {
        bail!("Git branch switch failed");
    }
    // The mutation succeeded. A timeout or metadata failure during the
    // optional refresh must not encourage the user to repeat it.
    let repository = root.canonicalize().unwrap_or_else(|_| root.to_owned());
    if let Ok(Some(snapshot)) = inspect(root)
        && snapshot.repository == repository
    {
        return Ok(snapshot);
    }
    Ok(BranchSnapshot {
        repository,
        current: Some(branch.to_owned()),
        detached_head: None,
        default_branch: None,
        branches: vec![BranchEntry {
            name: branch.to_owned(),
            checked_out_elsewhere: false,
            commit_id: None,
            updated_at: None,
            author: None,
        }],
        additions: 0,
        deletions: 0,
    })
}

fn git_stdout(cwd: &Path, deadline: Instant, args: &[&str]) -> anyhow::Result<String> {
    optional_stdout(cwd, deadline, args)?.context("failed to read Git metadata")
}

fn optional_stdout(cwd: &Path, deadline: Instant, args: &[&str]) -> anyhow::Result<Option<String>> {
    let (exit, out) = repo_status::output(git(cwd).args(args), deadline)?;
    if exit.success() {
        return Ok(Some(String::from_utf8_lossy(&out).trim().to_owned()));
    }
    if exit.code() == Some(1) {
        return Ok(None);
    }
    bail!("git {} exited with {exit}", args[0])
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn run_git(cwd: &Path, args: &[&str]) {
        let _ = crate::test_git::run(cwd, args);
    }

    fn repository() -> PathBuf {
        let root = std::env::temp_dir().join(format!("launcher-branch-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        crate::test_git::init_repo(&root, "main");
        fs::write(root.join("README.md"), "main\n").unwrap();
        run_git(&root, &["add", "."]);
        run_git(&root, &["commit", "-m", "initial"]);
        run_git(&root, &["branch", "feature"]);
        root
    }

    #[test]
    fn a_plain_folder_and_a_failed_checkout_inspection_are_distinct() {
        let root = std::env::temp_dir().join(format!("launcher-branch-test-{}", Uuid::new_v4()));
        let child = root.join("src");
        fs::create_dir_all(&child).unwrap();
        assert!(inspect(&child).unwrap().is_none());
        crate::test_git::init_repo(&root, "main");
        assert!(inspect(&child).unwrap().is_some());
        fs::write(root.join(".git/config"), "[bad config").unwrap();
        assert!(inspect(&child).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn branch_reads_honor_an_expired_deadline() {
        assert!(
            inspect_until(Path::new("."), Instant::now())
                .unwrap_err()
                .to_string()
                .contains("timed out")
        );
    }

    #[cfg(unix)]
    #[test]
    fn background_diff_never_invokes_a_configured_clean_filter() {
        let repo = repository();
        fs::write(repo.join(".gitattributes"), "README.md filter=fixture\n").unwrap();
        run_git(
            &repo,
            &[
                "config",
                "filter.fixture.clean",
                "touch .git/filter-ran; cat",
            ],
        );
        fs::write(repo.join("README.md"), "a different size\n").unwrap();
        let _ = inspect(&repo).unwrap().unwrap();
        assert!(!repo.join(".git/filter-ran").exists());
        let _ = fs::remove_dir_all(repo);
    }

    #[test]
    fn discovers_current_and_worktree_owned_branches() {
        let repository = repository();
        let other = repository.with_extension("other-worktree");
        run_git(
            &repository,
            &["worktree", "add", "-b", "occupied", other.to_str().unwrap()],
        );

        let snapshot = inspect(&repository).unwrap().unwrap();
        assert_eq!(snapshot.current.as_deref(), Some("main"));
        assert_eq!(snapshot.branches[0].name, "main");
        let head_oid = git_stdout(
            &repository,
            Instant::now() + INSPECT_BUDGET,
            &["rev-parse", "HEAD"],
        )
        .unwrap();
        assert_eq!(
            snapshot.branches[0].commit_id.as_deref(),
            Some(&head_oid[..6])
        );
        assert!(snapshot.branches[0].updated_at.is_some());
        assert!(
            snapshot.branches[0]
                .author
                .as_deref()
                .is_some_and(|author| !author.is_empty())
        );
        assert!(
            snapshot
                .branches
                .iter()
                .find(|branch| branch.name == "occupied")
                .unwrap()
                .checked_out_elsewhere
        );
        assert!(
            !snapshot
                .branches
                .iter()
                .find(|branch| branch.name == "feature")
                .unwrap()
                .checked_out_elsewhere
        );
        let _ = fs::remove_dir_all(&other);
        let _ = fs::remove_dir_all(&repository);
    }

    #[test]
    fn a_failed_metadata_refresh_cannot_turn_a_successful_switch_into_an_error() {
        let root = repository();
        // A valid filter subsection that cannot be represented by -c key=value.
        run_git(&root, &["config", "filter.a=b.clean", "cat"]);
        assert!(inspect(&root).is_err());
        let result = checkout(&root, "feature").unwrap();
        assert_eq!(result.current.as_deref(), Some("feature"));
        assert_eq!(result.repository, root.canonicalize().unwrap());
        assert_eq!(
            git_stdout(
                &root,
                Instant::now() + INSPECT_BUDGET,
                &["branch", "--show-current"],
            )
            .unwrap(),
            "feature"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn switches_and_creates_branches() {
        let repository = repository();
        let switched = checkout(&repository, "feature").unwrap();
        assert_eq!(switched.current.as_deref(), Some("feature"));

        let created = create_and_checkout(&repository, "topic/new-picker").unwrap();
        assert_eq!(created.current.as_deref(), Some("topic/new-picker"));
        assert!(
            created
                .branches
                .iter()
                .any(|branch| branch.name == "topic/new-picker")
        );
    }

    #[test]
    fn counts_tracked_worktree_changes() {
        let repository = repository();
        fs::write(repository.join("README.md"), "main\nsecond\n").unwrap();

        let snapshot = inspect(&repository).unwrap().unwrap();
        assert_eq!((snapshot.additions, snapshot.deletions), (1, 0));
    }

    #[test]
    fn counts_tracked_and_untracked_changes_in_a_linked_worktree() {
        let repository = repository();
        let worktree = repository.with_extension("linked-worktree");
        run_git(
            &repository,
            &[
                "worktree",
                "add",
                "-b",
                "linked-worktree",
                worktree.to_str().unwrap(),
            ],
        );
        fs::write(worktree.join("README.md"), "main\nsecond\n").unwrap();
        fs::write(worktree.join("new file.txt"), "first\nsecond").unwrap();
        fs::write(worktree.join("binary.dat"), b"binary\0content\n").unwrap();

        let snapshot = inspect(&worktree).unwrap().unwrap();
        assert_eq!((snapshot.additions, snapshot.deletions), (3, 0));
    }
}
