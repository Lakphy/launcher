//! Daemon-owned workspace filesystem and Git API.
//!
//! Paths in this module always name resources on the daemon host. A client
//! may display them, but must never reinterpret them against its own machine.

use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};

use crate::repo_sync::{self, Checkout};
use anyhow::{Context as _, anyhow, bail, ensure};

const MAX_HYDRATED_PATCH_BYTES: usize = 32 * 1024 * 1024;

pub use launcher_protocol::workspace::{
    ReviewDiffData, ReviewDiffSource, WorkingTreeEntry, WorkspaceOperation, WorkspaceResult,
};

pub fn execute(operation: WorkspaceOperation) -> anyhow::Result<WorkspaceResult> {
    // Worktree creation and checkpoint restores can race
    // a commit just like another client staging a file in this checkout.
    let _write = match &operation {
        WorkspaceOperation::CreateWorktree {
            project_path: cwd, ..
        }
        | WorkspaceOperation::RestoreRef { cwd, .. } => {
            Some(Checkout::open(&repo_sync::root(cwd)?)?.begin_write()?)
        }
        _ => None,
    };
    Ok(match operation {
        WorkspaceOperation::ListTree {
            root,
            expanded_paths,
        } => WorkspaceResult::WorkingTree {
            entries: list_tree(&root, &expanded_paths.into_iter().collect()),
        },
        WorkspaceOperation::BrowseDirectory { path } => {
            let home = dirs::home_dir().ok_or_else(|| anyhow!("home directory is unavailable"))?;
            let path = fs::canonicalize(path.as_deref().unwrap_or(&home)).with_context(|| {
                format!(
                    "could not open directory {}",
                    path.as_deref().unwrap_or(&home).display()
                )
            })?;
            if !fs::metadata(&path)?.is_dir() {
                bail!("not a directory: {}", path.display());
            }
            let filesystem_root = path
                .ancestors()
                .last()
                .map(Path::to_owned)
                .unwrap_or_else(|| path.clone());
            WorkspaceResult::Directory {
                parent: path.parent().map(Path::to_owned),
                entries: list_directory(&path)?,
                path,
                home,
                filesystem_root,
            }
        }
        WorkspaceOperation::ReadTextFile {
            root,
            relative_path,
        } => WorkspaceResult::TextFile {
            content: fs::read_to_string(resolve_workspace_path(&root, &relative_path)?)?,
        },
        WorkspaceOperation::WriteTextFile {
            root,
            relative_path,
            content,
        } => {
            fs::write(resolve_workspace_path(&root, &relative_path)?, content)?;
            WorkspaceResult::Ack
        }
        WorkspaceOperation::ListProjectFiles { root, cap } => WorkspaceResult::ProjectFiles {
            entries: crate::composer_complete::list_project_files(&root, cap),
        },
        WorkspaceOperation::DiscoverSlashCommands {
            provider,
            project_root,
            binary_override,
        } => WorkspaceResult::SlashCommands {
            commands: crate::composer_complete::discover_slash_commands(
                provider,
                &project_root,
                binary_override.as_deref(),
            ),
        },
        WorkspaceOperation::CreateProjectlessWorkspace { prompt } => {
            WorkspaceResult::ProjectlessWorkspace {
                cwd: crate::projectless::create_workspace(prompt.as_deref())?.cwd,
            }
        }
        WorkspaceOperation::MigrateProjectlessWorkspace { path } => {
            WorkspaceResult::ProjectlessWorkspace {
                cwd: crate::projectless::migrate_workspace(&path)?.cwd,
            }
        }
        WorkspaceOperation::InspectBranches {
            cwd,
            recursive: Some(true),
        } => inspect_repositories(&cwd),
        WorkspaceOperation::InspectBranches { cwd, .. } => WorkspaceResult::Branches {
            snapshot: crate::git_branch::inspect(&cwd)?,
        },
        WorkspaceOperation::CheckoutBranch {
            cwd,
            repository,
            branch,
            create,
        } => {
            let root = match repository {
                Some(repository) => review_repository(&cwd, &repository)?,
                None => repo_sync::root(&cwd)?,
            };
            WorkspaceResult::BranchChanged {
                snapshot: crate::git_branch::switch(&root, &branch, create)?,
            }
        }
        WorkspaceOperation::CreateWorktree {
            project_path,
            project_id,
            session_id,
            prompt,
            base_branch,
        } => WorkspaceResult::WorktreeCreated {
            worktree: crate::worktree::create(
                &project_path,
                project_id,
                session_id,
                &prompt,
                base_branch.as_deref(),
            )?,
        },
        WorkspaceOperation::InspectCommit { cwd, repository } => WorkspaceResult::CommitSnapshot {
            snapshot: match repository {
                Some(repository) => {
                    crate::git_commit::inspect_review(&review_repository(&cwd, &repository)?)?
                }
                None => crate::git_commit::inspect(&cwd)?,
            },
        },
        WorkspaceOperation::GenerateCommitMessage {
            cwd,
            repository,
            include_unstaged,
            invocation,
        } => {
            // ReviewCommit only consumes the index. Keep the provider prompt
            // equally scoped even with a stale client preference.
            let include_unstaged = repository.is_none() && include_unstaged;
            let root = match repository {
                Some(repository) => review_repository(&cwd, &repository)?,
                None if include_unstaged => cwd,
                None => repo_sync::root(&cwd)?,
            };
            WorkspaceResult::CommitMessage {
                message: crate::git_commit::generate_message(&root, include_unstaged, &invocation)?,
            }
        }
        WorkspaceOperation::Commit {
            cwd,
            message,
            include_unstaged,
            push,
            expected_revision,
        } => {
            crate::git_commit::commit_and_push(
                &repo_sync::root(&cwd)?,
                &message,
                include_unstaged.then_some(cwd.as_path()),
                push,
                expected_revision.as_deref(),
            )?;
            WorkspaceResult::Ack
        }
        WorkspaceOperation::Push {
            cwd,
            expected_revision,
        } => {
            crate::git_commit::push_checkout(
                &repo_sync::root(&cwd)?,
                expected_revision.as_deref(),
            )?;
            WorkspaceResult::Ack
        }
        WorkspaceOperation::SetReviewFileStaged {
            cwd,
            repository,
            relative_path,
            staged,
        } => {
            let root = review_repository(&cwd, &repository)?;
            set_review_file_staged(&root, &relative_path, staged)?;
            WorkspaceResult::Ack
        }
        WorkspaceOperation::ReviewCommit {
            cwd,
            repository,
            message,
            push,
            expected_revision,
        } => {
            let root = review_repository(&cwd, &repository)?;
            crate::git_commit::commit_and_push(
                &root,
                &message,
                None,
                push,
                expected_revision.as_deref(),
            )?;
            WorkspaceResult::Ack
        }
        WorkspaceOperation::ReviewPush {
            cwd,
            repository,
            expected_revision,
        } => {
            let root = review_repository(&cwd, &repository)?;
            crate::git_commit::push_checkout(&root, expected_revision.as_deref())?;
            WorkspaceResult::Ack
        }
        WorkspaceOperation::Fetch { cwd } => {
            crate::repo_sync::fetch(&cwd)?;
            WorkspaceResult::Ack
        }
        WorkspaceOperation::Pull { cwd } => {
            crate::repo_sync::pull(&cwd)?;
            WorkspaceResult::Ack
        }
        WorkspaceOperation::CaptureTurnStart {
            cwd,
            session_id,
            turn_count,
            report_available,
        } => {
            let available = crate::checkpoint::capture_turn_start(&cwd, session_id, turn_count)?;
            if report_available == Some(true) {
                WorkspaceResult::Bool { value: available }
            } else {
                WorkspaceResult::Ack
            }
        }
        WorkspaceOperation::CaptureTurn {
            cwd,
            session_id,
            turn_count,
        } => WorkspaceResult::Checkpoint {
            checkpoint: crate::checkpoint::capture_turn(&cwd, session_id, turn_count)?,
        },
        WorkspaceOperation::CaptureRef { cwd, git_ref } => {
            crate::checkpoint::capture_ref(&cwd, &git_ref)?;
            WorkspaceResult::Ack
        }
        WorkspaceOperation::RestoreRef { cwd, git_ref } => {
            crate::checkpoint::restore_ref(&cwd, &git_ref)?;
            WorkspaceResult::Ack
        }
        WorkspaceOperation::HasRef { cwd, git_ref } => WorkspaceResult::Bool {
            value: crate::checkpoint::has_ref(&cwd, &git_ref),
        },
        WorkspaceOperation::SessionTurnRefs { cwd, session_id } => {
            let mut turn_counts = crate::checkpoint::session_turn_refs(&cwd, session_id)
                .into_iter()
                .collect::<Vec<_>>();
            turn_counts.sort_unstable();
            WorkspaceResult::TurnRefs { turn_counts }
        }
        WorkspaceOperation::DeleteRef { cwd, git_ref } => {
            crate::checkpoint::delete_ref(&cwd, &git_ref)?;
            WorkspaceResult::Ack
        }
        WorkspaceOperation::DeleteTurnRefsAfter {
            cwd,
            session_id,
            retained_turn_count,
            previous_turn_count,
        } => {
            crate::checkpoint::delete_turn_refs_after(
                &cwd,
                session_id,
                retained_turn_count,
                previous_turn_count,
            )?;
            WorkspaceResult::Ack
        }
        WorkspaceOperation::DeleteSessionRefs { cwd, session_id } => {
            crate::checkpoint::delete_all_session_refs(&cwd, session_id)?;
            WorkspaceResult::Ack
        }
        WorkspaceOperation::CopySessionRefs {
            cwd,
            source_session_id,
            target_session_id,
            through_turn_count,
        } => {
            crate::checkpoint::copy_session_refs(
                &cwd,
                source_session_id,
                target_session_id,
                through_turn_count,
            )?;
            WorkspaceResult::Ack
        }
        WorkspaceOperation::CollectReviewDiff {
            cwd,
            repository,
            source,
        } => {
            let root = match repository {
                Some(repository) => review_repository(&cwd, &repository)?,
                None => cwd,
            };
            WorkspaceResult::ReviewDiff {
                data: collect_review_diff(&root, source)?,
            }
        }
    })
}

fn inspect_repositories(cwd: &Path) -> WorkspaceResult {
    use std::time::{Duration, Instant};

    let discovery = crate::repo_discovery::discover_repositories(cwd);
    let mut entries: Vec<_> = discovery
        .roots
        .into_iter()
        .map(|root| launcher_protocol::git::Repository { root, status: None })
        .collect();
    // Preserve the discovery order. Use the current worker for one subtree
    // and at most three additional workers, even for a directory of hundreds.
    let batch_size = entries.len().div_ceil(4).max(1);
    let deadline = Instant::now() + Duration::from_secs(12);
    std::thread::scope(|scope| {
        let read = |batch: &mut [launcher_protocol::git::Repository]| {
            for entry in batch {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let limit = deadline.min(now + Duration::from_secs(4));
                entry.status = crate::repo_status::read(&entry.root, limit).ok();
            }
        };
        let mut batches = entries.chunks_mut(batch_size);
        let first = batches.next();
        for batch in batches {
            scope.spawn(move || read(batch));
        }
        if let Some(first) = first {
            read(first);
        }
    });
    WorkspaceResult::Repositories {
        entries,
        incomplete: discovery.incomplete || Instant::now() >= deadline,
    }
}

fn resolve_workspace_path(root: &Path, relative: &Path) -> anyhow::Result<PathBuf> {
    if relative.as_os_str().is_empty()
        || relative.is_absolute()
        || relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        bail!("workspace path must be a non-empty relative path");
    }
    Ok(root.join(relative))
}

fn list_tree(root: &Path, expanded_paths: &HashSet<PathBuf>) -> Vec<WorkingTreeEntry> {
    fn visit(
        directory: &Path,
        relative_directory: &Path,
        depth: usize,
        expanded_paths: &HashSet<PathBuf>,
        output: &mut Vec<WorkingTreeEntry>,
    ) {
        let Ok(entries) = fs::read_dir(directory) else {
            return;
        };
        let mut children = entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name == ".git" {
                    return None;
                }
                let is_dir = entry.file_type().ok()?.is_dir();
                Some((entry.path(), name, is_dir))
            })
            .collect::<Vec<_>>();
        children.sort_by_key(|(_, name, is_dir)| (!*is_dir, name.to_lowercase()));
        for (absolute_path, name, is_dir) in children {
            let relative_path = relative_directory.join(&name);
            let expanded = is_dir && expanded_paths.contains(&absolute_path);
            output.push(WorkingTreeEntry {
                relative_path: relative_path.to_string_lossy().into_owned(),
                absolute_path: absolute_path.clone(),
                name,
                is_dir,
                expanded,
                depth,
            });
            if expanded {
                visit(
                    &absolute_path,
                    &relative_path,
                    depth + 1,
                    expanded_paths,
                    output,
                );
            }
        }
    }
    let mut output = Vec::new();
    visit(root, Path::new(""), 0, expanded_paths, &mut output);
    output
}

fn list_directory(directory: &Path) -> anyhow::Result<Vec<WorkingTreeEntry>> {
    let mut entries = fs::read_dir(directory)
        .with_context(|| format!("could not read directory {}", directory.display()))?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_dir = fs::metadata(entry.path()).ok()?.is_dir();
            Some(WorkingTreeEntry {
                relative_path: name.clone(),
                absolute_path: entry.path(),
                name,
                is_dir,
                expanded: false,
                depth: 0,
            })
        })
        .collect::<Vec<_>>();
    entries.sort_by_key(|entry| (!entry.is_dir, entry.name.to_lowercase()));
    Ok(entries)
}

#[derive(Clone, Debug)]
struct DiffRange {
    from: String,
    to: String,
    /// HEAD → index → worktree, captured only for a combined review.
    index_tree: Option<String>,
}

/// A stored selection can outlive a checkout. In particular, never allow Git
/// to fall back to its parent when the selected checkout's marker disappears.
fn review_repository(cwd: &Path, repository: &Path) -> anyhow::Result<PathBuf> {
    let workspace = fs::canonicalize(cwd)?;
    let root = fs::canonicalize(repository)?;
    // Discovery never descends through symlinks. If a nested checkout is
    // replaced by a link, do not redirect a stale button to a sibling.
    if let Ok(relative) = repository
        .strip_prefix(cwd)
        .or_else(|_| repository.strip_prefix(&workspace))
        && workspace.join(relative) != root
    {
        bail!("the selected repository is no longer available");
    }
    if let Ok(relative) = root.strip_prefix(&workspace) {
        if relative.components().any(|part| part.as_os_str() == ".git") {
            bail!("cannot review Git storage directories");
        }
    } else if !workspace.starts_with(&root) || repo_sync::root(&workspace)? != root {
        bail!("the selected repository is outside this workspace");
    }
    if repo_sync::root(&root)? != root {
        bail!("the selected repository is no longer available");
    }
    Ok(root)
}

fn set_review_file_staged(root: &Path, relative: &Path, staged: bool) -> anyhow::Result<()> {
    let name = relative.to_str().context("invalid review file name")?;
    let invalid = "expected a single file in the selected repository";
    let file = resolve_workspace_path(root, relative)?;
    let mut parent = root.to_owned();
    for component in relative.components() {
        ensure!(!component.as_os_str().eq_ignore_ascii_case(".git"), invalid);
        parent.push(component);
        if parent == file {
            break;
        }
        // Deleted files may have lost their containing directories too.
        match parent.symlink_metadata() {
            Ok(metadata) => {
                ensure!(metadata.is_dir(), invalid);
                ensure!(!parent.join(".git").try_exists()?, invalid);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    match file.symlink_metadata() {
        Ok(metadata) => ensure!(metadata.is_file() || metadata.is_symlink(), invalid),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    // Even a literal pathspec can match a whole subtree, including a
    // directory that has just been deleted. Check Git's exact NUL-delimited
    // names before writing. Never feed a rendered name back to a shell.
    let checkout = Checkout::open(root)?;
    let _write = checkout.begin_write()?;
    let candidates = if staged {
        checkout.run(&[
            "--literal-pathspecs",
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            name,
        ])?
    } else {
        checkout.run(&[
            "--literal-pathspecs",
            "diff",
            "--cached",
            "--name-only",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--",
            name,
        ])?
    };
    ensure!(
        candidates.status.success()
            && candidates.stdout.strip_suffix(&[0]) == Some(name.as_bytes()),
        invalid
    );
    let result = if staged {
        checkout.run(&["--literal-pathspecs", "add", "-A", "--", name])?
    } else {
        // The path form of reset only touches the index and also handles
        // paths staged before the repository's first commit.
        checkout.run(&["--literal-pathspecs", "reset", "--quiet", "--", name])?
    };
    ensure!(
        result.status.success(),
        "could not update the selected Git index"
    );
    Ok(())
}

fn changed_names(cwd: &Path, from: &str, to: &str) -> anyhow::Result<Vec<String>> {
    let output = repo_sync::plain_git()
        .current_dir(cwd)
        .args([
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            from,
            to,
            "--",
            ".",
        ])
        .output()?;
    ensure!(output.status.success(), "could not inspect the Git index");
    Ok(output
        .stdout
        .split(|&byte| byte == 0)
        .filter(|name| !name.is_empty())
        // A lossy conversion must never target a different file.
        .filter_map(|name| std::str::from_utf8(name).ok().map(str::to_owned))
        .collect())
}

fn collect_review_diff(cwd: &Path, source: ReviewDiffSource) -> anyhow::Result<ReviewDiffData> {
    ensure_repository(cwd)?;
    let range = resolve_diff_range(cwd, source)?;
    let stats = diff_command(cwd, &range, "--numstat").output()?;
    if !stats.status.success() {
        bail!("{}", command_error(&stats));
    }
    let numstat = diff_text(stats.stdout);
    let (staged_paths, unstaged_paths) = match &range.index_tree {
        Some(index) => (
            changed_names(cwd, &range.from, index)?,
            changed_names(cwd, index, &range.to)?,
        ),
        None => (Vec::new(), Vec::new()),
    };
    let (patch, complete_context) = review_patch(cwd, &range, MAX_HYDRATED_PATCH_BYTES)?;
    Ok(ReviewDiffData {
        source,
        numstat,
        patch,
        complete_context,
        staged_paths,
        unstaged_paths,
    })
}

fn resolve_diff_range(cwd: &Path, source: ReviewDiffSource) -> anyhow::Result<DiffRange> {
    let head = match resolve(cwd, "HEAD") {
        Some(head) => head,
        None => empty_tree(cwd)?,
    };
    Ok(match source {
        ReviewDiffSource::LastTurn {
            session_id,
            turn_count,
            ..
        } => {
            if turn_count == 0 {
                bail!("the first checkpoint is a baseline, not a completed turn");
            }
            let diff_base_ref = crate::checkpoint::turn_diff_base_ref(session_id, turn_count);
            let start_ref = crate::checkpoint::turn_start_ref(session_id, turn_count);
            let legacy_ref = crate::checkpoint::checkpoint_ref(session_id, turn_count - 1);
            let to_ref = crate::checkpoint::checkpoint_ref(session_id, turn_count);
            DiffRange {
                index_tree: None,
                from: resolve(cwd, &diff_base_ref)
                    .or_else(|| resolve(cwd, &start_ref))
                    .or_else(|| resolve(cwd, &legacy_ref))
                    .ok_or_else(|| anyhow!("the turn's starting checkpoint is unavailable"))?,
                to: resolve(cwd, &to_ref)
                    .ok_or_else(|| anyhow!("the turn's ending checkpoint is unavailable"))?,
            }
        }
        ReviewDiffSource::Uncommitted | ReviewDiffSource::Unstaged | ReviewDiffSource::Staged => {
            local_review_range(cwd, source, head)?
        }
        ReviewDiffSource::Committed => DiffRange {
            index_tree: None,
            from: branch_base(cwd)?,
            to: head,
        },
        ReviewDiffSource::Branch => local_review_range(cwd, source, branch_base(cwd)?)?,
    })
}

// New repositories can use either SHA-1 or SHA-256. Compute the empty
// tree with the repository's object format, without writing a placeholder.
fn empty_tree(cwd: &Path) -> anyhow::Result<String> {
    Ok(git(cwd, ["hash-object", "-t", "tree", "--stdin"])?
        .trim()
        .to_owned())
}

fn branch_base(cwd: &Path) -> anyhow::Result<String> {
    let Some(snapshot) = crate::git_branch::inspect(cwd)? else {
        bail!("the workspace is not a Git repository");
    };
    let Some(head) = resolve(cwd, "HEAD") else {
        return empty_tree(cwd);
    };
    let current = snapshot.current.as_deref();
    let default_branch = snapshot
        .default_branch
        .filter(|branch| current != Some(branch.as_str()))
        .or_else(|| {
            ["main", "master"]
                .into_iter()
                .find(|candidate| {
                    current != Some(*candidate)
                        && snapshot
                            .branches
                            .iter()
                            .any(|branch| branch.name == *candidate)
                })
                .map(str::to_owned)
        });
    let Some(default_branch) = default_branch else {
        return Ok(head);
    };
    let output = git(cwd, ["merge-base", "HEAD", default_branch.as_str()])?;
    let base = output.trim();
    Ok(if base.is_empty() {
        head
    } else {
        base.to_owned()
    })
}

/// Snapshot the user's index once, then work on a private copy. Even
/// write-tree can refresh the cache-tree extension. Keeping the real index
/// untouched also lets Staged and Unstaged use a consistent base.
fn local_review_range(
    cwd: &Path,
    source: ReviewDiffSource,
    base: String,
) -> anyhow::Result<DiffRange> {
    use std::time::{Duration, Instant};

    let directory = git(cwd, ["rev-parse", "--absolute-git-dir"])?;
    let directory = Path::new(directory.strip_suffix('\n').unwrap_or(&directory));
    if !directory.is_absolute() {
        bail!("Git did not return an absolute index directory");
    }
    let index = directory.join(format!("launcher-review-index-{}", uuid::Uuid::new_v4()));
    let result = (|| {
        let original = directory.join("index");
        if original.try_exists()? {
            fs::copy(original, &index).context("could not copy the Git index")?;
        }
        // write-tree can revalidate an entry with a racy timestamp and
        // invoke its clean filter, so apply the overrides to every command.
        let deadline = Instant::now() + Duration::from_secs(30);
        let overrides = crate::repo_status::filter_overrides(cwd, deadline)?;
        let command = || {
            let mut cmd = repo_sync::plain_git();
            for setting in &overrides {
                cmd.arg("-c").arg(setting);
            }
            cmd.current_dir(cwd)
                .env("GIT_INDEX_FILE", &index)
                .env("GIT_NO_LAZY_FETCH", "1")
                .env("GIT_ALLOW_PROTOCOL", "")
                .args([
                    "-c",
                    "core.fsmonitor=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                ]);
            cmd
        };
        let write_tree = || -> anyhow::Result<String> {
            let output = command().arg("write-tree").output()?;
            if !output.status.success() {
                bail!("{}", command_error(&output));
            }
            Ok(String::from_utf8(output.stdout)?.trim().to_owned())
        };
        if source == ReviewDiffSource::Staged {
            return Ok(DiffRange {
                index_tree: None,
                from: base,
                to: write_tree()?,
            });
        }
        let from = if source == ReviewDiffSource::Unstaged {
            write_tree()?
        } else {
            base
        };
        // An unmerged index cannot be written as a tree. Still show the
        // combined patch, without guessing stage/unstage actions for it.
        let index_tree = if source == ReviewDiffSource::Uncommitted {
            write_tree().ok()
        } else {
            None
        };

        let paths = repo_sync::add_pathspecs(&mut command(), ".", deadline)?;
        let output = crate::command_env::run_capture_with_input(
            command().args(repo_sync::ADD_ARGS),
            deadline.saturating_duration_since(Instant::now()),
            Some(paths),
        )?;
        ensure!(
            output.status.success(),
            "could not collect workspace changes"
        );
        Ok(DiffRange {
            from,
            to: write_tree()?,
            index_tree,
        })
    })();
    let _ = fs::remove_file(&index);
    let _ = fs::remove_file(index.with_extension("lock"));
    result
}

fn diff_command(cwd: &Path, range: &DiffRange, mode: &str) -> Command {
    let mut command = repo_sync::plain_git();
    command
        .args([
            "-c",
            "core.quotePath=false",
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--no-color",
            mode,
            "--no-renames",
        ])
        .arg(&range.from)
        .arg(&range.to)
        .args(["--", "."])
        .current_dir(cwd);
    command
}

fn diff_text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes)
        .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned())
}

fn review_patch(cwd: &Path, range: &DiffRange, limit: usize) -> anyhow::Result<(String, bool)> {
    for (mode, full) in [("--unified=2147483647", true), ("--unified=3", false)] {
        let mut child = diff_command(cwd, range, mode)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("failed to generate Git diff")?;
        // Drain diagnostics concurrently so a full stderr pipe cannot stall
        // the producer while we read stdout. Always reap it, even on errors.
        let mut stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let mut bytes = Vec::new();
        let (overflow, status, error) = std::thread::scope(|scope| {
            let errors = scope.spawn(move || {
                let mut error = Vec::new();
                let _ = stderr.by_ref().take(64 * 1024).read_to_end(&mut error);
                let _ = std::io::copy(&mut stderr, &mut std::io::sink());
                error
            });
            let overflow = stdout
                .by_ref()
                .take(limit as u64)
                .read_to_end(&mut bytes)
                .and_then(|_| stdout.read(&mut [0u8; 1]))
                .map(|n| n != 0);
            drop(stdout);
            if !matches!(overflow, Ok(false)) {
                let _ = child.kill();
            }
            (overflow, child.wait(), errors.join().unwrap())
        });
        let status = status?;
        if overflow? {
            if full {
                // Drop the full-context buffer before starting compact Git.
                continue;
            }
            // A generated file may exceed the limit even without context.
            // Keep complete lines only. The numstat summary remains intact.
            bytes.truncate(bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1));
        } else if !status.success() {
            bail!(
                "{}",
                command_error(&Output {
                    status,
                    stdout: Vec::new(),
                    stderr: error
                })
            );
        }
        return Ok((diff_text(bytes), full));
    }
    unreachable!("the compact diff always returns a result")
}

fn ensure_repository(cwd: &Path) -> anyhow::Result<()> {
    let output = repo_sync::plain_git()
        .args(["rev-parse", "--is-inside-work-tree"])
        .current_dir(cwd)
        .output()
        .context("failed to inspect Git workspace")?;
    if output.status.success() && output.stdout.trim_ascii() == b"true" {
        Ok(())
    } else {
        bail!("the workspace is not a Git repository")
    }
}

fn resolve(cwd: &Path, revision: &str) -> Option<String> {
    let output = repo_sync::plain_git()
        .args(["rev-parse", "--verify", &format!("{revision}^{{commit}}")])
        .current_dir(cwd)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn git<I, S>(cwd: &Path, args: I) -> anyhow::Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let output = repo_sync::plain_git()
        .args(args)
        .current_dir(cwd)
        .output()
        .context("failed to execute git")?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        bail!("{}", command_error(&output))
    }
}

fn command_error(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if stderr.is_empty() {
        format!("git exited with {}", output.status)
    } else {
        stderr
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use uuid::Uuid;

    fn git_ok(cwd: &Path, args: &[&str]) {
        let output = repo_sync::plain_git()
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", command_error(&output));
    }

    fn repository() -> PathBuf {
        let root = std::env::temp_dir().join(format!("launcher-workspace-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        git_ok(&root, &["init", "-b", "main"]);
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/lib.rs"), "fn baseline() {}\n").unwrap();
        git_ok(&root, &["add", "."]);
        git_ok(
            &root,
            &[
                "-c",
                "user.name=Launcher Tests",
                "-c",
                "user.email=launcher@example.com",
                "commit",
                "-m",
                "baseline",
            ],
        );
        root
    }

    #[test]
    fn turn_start_reports_missing_worktree_before_edits_and_keeps_legacy_ack() {
        use crate::checkpoint::{capture_turn, has_ref, turn_start_ref};
        use crate::model::CheckpointStatus;
        let root = std::env::temp_dir().join(format!("launcher-no-git-{}", Uuid::new_v4()));
        let cwd = root.join("project");
        fs::create_dir_all(&cwd).unwrap();
        let file = cwd.join("existing.txt");
        fs::write(&file, "original").unwrap();
        let session_id = Uuid::new_v4();
        let capture = |cwd: &Path| {
            execute(WorkspaceOperation::CaptureTurnStart {
                cwd: cwd.to_owned(),
                session_id,
                turn_count: 1,
                report_available: Some(true),
            })
            .unwrap()
        };
        let legacy = serde_json::from_value(serde_json::json!({
            "type": "captureTurnStart", "cwd": cwd, "session_id": session_id, "turn_count": 1,
        }))
        .unwrap();
        assert!(matches!(execute(legacy).unwrap(), WorkspaceResult::Ack));
        assert!(matches!(
            capture(&cwd),
            WorkspaceResult::Bool { value: false }
        ));
        assert_eq!(fs::read_to_string(&file).unwrap(), "original");
        assert!(!cwd.join(".git").exists());
        fs::write(&file, "edited").unwrap();
        assert_eq!(
            capture_turn(&cwd, session_id, 1).unwrap().status,
            CheckpointStatus::Unavailable
        );

        // A subdirectory of an unborn checkout is valid, its Git metadata
        // directory is not, even though rev-parse exits successfully there.
        git_ok(&root, &["init", "-b", "main"]);
        assert!(matches!(
            capture(&root.join(".git")),
            WorkspaceResult::Bool { value: false }
        ));
        assert!(matches!(
            capture(&cwd),
            WorkspaceResult::Bool { value: true }
        ));
        assert!(has_ref(&cwd, &turn_start_ref(session_id, 1)));
        assert_eq!(fs::read_to_string(&file).unwrap(), "edited");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn commit_then_failed_push_reports_that_only_push_should_be_retried() {
        let root = repository();
        git_ok(&root, &["config", "user.name", "Launcher Tests"]);
        git_ok(&root, &["config", "user.email", "launcher@example.com"]);
        fs::write(root.join("src/lib.rs"), "fn changed() {}\n").unwrap();
        let error = execute(WorkspaceOperation::Commit {
            expected_revision: None,
            cwd: root.clone(),
            message: "local change".into(),
            include_unstaged: true,
            push: true,
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "commit succeeded but push failed");
        git_ok(&root, &["rev-parse", "--verify", "HEAD^"]);
        git_ok(&root, &["diff", "--quiet", "HEAD"]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn recursive_branch_query_reports_real_divergence_and_nested_changes() {
        let root = repository();
        // Two local commits on different sides of the recorded upstream.
        // No network access, external remote or credentials are needed.
        git_ok(&root, &["config", "user.name", "Launcher Tests"]);
        git_ok(&root, &["config", "user.email", "launcher@example.com"]);
        git_ok(&root, &["remote", "add", "origin", "."]);
        git_ok(&root, &["checkout", "-b", "other"]);
        git_ok(&root, &["commit", "--allow-empty", "-m", "remote"]);
        git_ok(&root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git_ok(&root, &["checkout", "main"]);
        git_ok(&root, &["branch", "--set-upstream-to=origin/main"]);
        git_ok(&root, &["commit", "--allow-empty", "-m", "local"]);

        let child = root.join("packages/service");
        fs::create_dir_all(&child).unwrap();
        git_ok(&child, &["init", "-b", "feature"]);
        fs::write(child.join("one"), "staged").unwrap();
        git_ok(&child, &["add", "-f", "one"]);
        fs::write(child.join("one"), "changed again").unwrap();
        fs::write(child.join("two"), "untracked").unwrap();
        let WorkspaceResult::Repositories {
            entries,
            incomplete,
        } = execute(WorkspaceOperation::InspectBranches {
            cwd: root.clone(),
            recursive: Some(true),
        })
        .unwrap()
        else {
            panic!("expected repository overview")
        };
        assert!(!incomplete);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].root, root);
        let main = entries[0].status.as_ref().unwrap();
        assert_eq!(main.upstream.as_deref(), Some("origin/main"));
        assert_eq!(main.divergence, Some((1, 1)));
        assert_eq!(entries[1].root, child);
        let nested = entries[1].status.as_ref().unwrap();
        assert_eq!(nested.branch, "feature");
        assert_eq!(nested.upstream, None);
        assert_eq!(
            (nested.uncommitted, nested.staged, nested.unstaged),
            (2, 1, 2)
        );
        fs::remove_dir_all(root).unwrap();
    }

    fn collect(root: &Path, source: ReviewDiffSource) -> ReviewDiffData {
        let WorkspaceResult::ReviewDiff { data } = execute(WorkspaceOperation::CollectReviewDiff {
            cwd: root.to_path_buf(),
            repository: None,
            source,
        })
        .unwrap() else {
            panic!("unexpected workspace response")
        };
        data
    }

    fn numstat_summary(numstat: &str) -> (usize, u64, u64) {
        let mut files = 0;
        let mut additions = 0;
        let mut deletions = 0;
        for line in numstat.lines().filter(|line| !line.is_empty()) {
            let mut fields = line.splitn(3, '\t');
            additions += fields
                .next()
                .and_then(|value| value.parse().ok())
                .unwrap_or(0);
            deletions += fields
                .next()
                .and_then(|value| value.parse().ok())
                .unwrap_or(0);
            assert!(fields.next().is_some(), "numstat row is missing its path");
            files += 1;
        }
        (files, additions, deletions)
    }

    #[test]
    fn directory_browser_lists_an_arbitrary_daemon_directory() {
        let directory =
            std::env::temp_dir().join(format!("launcher-directory-browser-{}", Uuid::new_v4()));
        fs::create_dir_all(directory.join("folder")).unwrap();
        fs::create_dir_all(directory.join(".git")).unwrap();
        fs::write(directory.join("notes.txt"), "notes").unwrap();

        let WorkspaceResult::Directory {
            path,
            parent,
            entries,
            ..
        } = execute(WorkspaceOperation::BrowseDirectory {
            path: Some(directory.clone()),
        })
        .unwrap()
        else {
            panic!("unexpected workspace response")
        };

        assert_eq!(path, fs::canonicalize(&directory).unwrap());
        assert_eq!(parent, path.parent().map(Path::to_owned));
        assert_eq!(
            entries
                .iter()
                .map(|entry| (&*entry.name, entry.is_dir))
                .collect::<Vec<_>>(),
            [(".git", true), ("folder", true), ("notes.txt", false)]
        );

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn file_reader_keeps_the_complete_disk_content() {
        let root = std::env::temp_dir().join(format!("launcher-editor-file-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let content = "line\n".repeat(10_000);
        fs::write(root.join("large.txt"), &content).unwrap();

        let WorkspaceResult::TextFile { content: restored } =
            execute(WorkspaceOperation::ReadTextFile {
                root: root.clone(),
                relative_path: PathBuf::from("large.txt"),
            })
            .unwrap()
        else {
            panic!("unexpected workspace response")
        };
        assert_eq!(restored, content);
        assert!(
            execute(WorkspaceOperation::ReadTextFile {
                root: root.clone(),
                relative_path: PathBuf::from("missing.txt"),
            })
            .is_err()
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn review_patch_falls_back_and_bounds_even_compact_output() {
        let root = repository();
        let file = root.join("src/lib.rs");
        fs::write(&file, "same\n".repeat(5000)).unwrap();
        let from = crate::checkpoint::capture_worktree_commit(&root).unwrap();
        fs::write(&file, format!("{}changed\n", "same\n".repeat(5000))).unwrap();
        let to = crate::checkpoint::capture_worktree_commit(&root).unwrap();
        let (patch, full) = review_patch(
            &root,
            &DiffRange {
                from: from.clone(),
                to,
                index_tree: None,
            },
            512,
        )
        .unwrap();
        assert!(!full && patch.contains("+changed") && patch.len() <= 512);
        fs::write(&file, "新内容\n".repeat(5000)).unwrap();
        let to = crate::checkpoint::capture_worktree_commit(&root).unwrap();
        let (patch, full) = review_patch(
            &root,
            &DiffRange {
                from,
                to,
                index_tree: None,
            },
            512,
        )
        .unwrap();
        assert!(!full && patch.ends_with('\n') && patch.len() <= 512);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn source_modes_compare_consistent_git_snapshots() {
        let root = repository();
        git_ok(&root, &["switch", "-c", "feature"]);
        fs::write(root.join("src/lib.rs"), "fn committed() {}\n").unwrap();
        git_ok(&root, &["add", "src/lib.rs"]);
        git_ok(
            &root,
            &[
                "-c",
                "user.name=Launcher Tests",
                "-c",
                "user.email=launcher@example.com",
                "commit",
                "-m",
                "feature",
            ],
        );
        fs::write(
            root.join("src/lib.rs"),
            "fn committed() {}\nfn staged() {}\n",
        )
        .unwrap();
        git_ok(&root, &["add", "src/lib.rs"]);
        fs::write(
            root.join("src/lib.rs"),
            "fn committed() {}\nfn staged() {}\nfn unstaged() {}\n",
        )
        .unwrap();
        fs::write(root.join("new file.txt"), "untracked\n").unwrap();

        let committed = collect(&root, ReviewDiffSource::Committed);
        let staged = collect(&root, ReviewDiffSource::Staged);
        let unstaged = collect(&root, ReviewDiffSource::Unstaged);
        let uncommitted = collect(&root, ReviewDiffSource::Uncommitted);
        let branch = collect(&root, ReviewDiffSource::Branch);

        assert_eq!(numstat_summary(&committed.numstat), (1, 1, 1));
        assert_eq!(numstat_summary(&staged.numstat), (1, 1, 0));
        assert_eq!(
            numstat_summary(&unstaged.numstat),
            (2, 2, 0),
            "unstaged includes untracked files"
        );
        assert_eq!(numstat_summary(&uncommitted.numstat), (2, 3, 0));
        assert_eq!(numstat_summary(&branch.numstat), (2, 4, 1));
        fs::remove_dir_all(root).ok();
    }

    fn review_in(
        cwd: &Path,
        repository: &Path,
        source: ReviewDiffSource,
    ) -> anyhow::Result<ReviewDiffData> {
        let WorkspaceResult::ReviewDiff { data } =
            execute(WorkspaceOperation::CollectReviewDiff {
                cwd: cwd.to_owned(),
                repository: Some(repository.to_owned()),
                source,
            })?
        else {
            panic!("unexpected workspace response")
        };
        Ok(data)
    }

    fn set_staged(cwd: &Path, repository: &Path, name: &str, staged: bool) -> anyhow::Result<()> {
        let result = execute(WorkspaceOperation::SetReviewFileStaged {
            cwd: cwd.to_owned(),
            repository: repository.to_owned(),
            relative_path: PathBuf::from(name),
            staged,
        })?;
        assert!(matches!(result, WorkspaceResult::Ack));
        Ok(())
    }

    #[test]
    fn review_stages_one_literal_file_in_an_unborn_child_and_preserves_edits() {
        // Both names are valid on Windows. As a Git pathspec the bracket
        // expression would also select the sibling with a leading dash.
        assert_literal_review_staging("[-] 文件.txt", "- 文件.txt");
    }

    #[cfg(unix)]
    #[test]
    fn review_treats_pathspec_magic_quotes_and_newlines_as_literal_names() {
        assert_literal_review_staging(":(glob)*", "-quote\" 文件\n");
    }

    fn assert_literal_review_staging(name: &str, other: &str) {
        use ReviewDiffSource::{Staged, Uncommitted};
        let root = repository();
        let child = root.join("child");
        fs::create_dir_all(&child).unwrap();
        git_ok(&child, &["init", "-b", "main"]);
        fs::write(child.join(name), "first\n").unwrap();
        fs::write(child.join(other), "other\n").unwrap();
        let parent_index = fs::read(root.join(".git/index")).unwrap();
        set_staged(&root, &child, name, true).unwrap();
        fs::write(child.join(name), "first\nsecond\n").unwrap();
        let all = review_in(&root, &child, Uncommitted).unwrap();
        assert_eq!(all.staged_paths, [name]);
        assert_eq!(all.unstaged_paths, [other, name]);
        assert!(
            !review_in(&root, &child, Staged)
                .unwrap()
                .patch
                .contains("second")
        );
        set_staged(&root, &child, other, true).unwrap();
        set_staged(&root, &child, name, false).unwrap();
        let all = review_in(&root, &child, Uncommitted).unwrap();
        assert_eq!(all.staged_paths, [other]);
        assert_eq!(all.unstaged_paths, [name]);
        assert_eq!(
            fs::read_to_string(child.join(name)).unwrap(),
            "first\nsecond\n"
        );
        set_staged(&root, &child, other, false).unwrap();
        assert!(review_in(&root, &child, Staged).unwrap().numstat.is_empty());
        assert_eq!(fs::read(root.join(".git/index")).unwrap(), parent_index);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn review_can_stage_and_unstage_a_deletion_without_resetting_siblings() {
        let root = repository();
        fs::write(root.join("keep"), "unrelated\n").unwrap();
        git_ok(&root, &["add", "keep"]);
        fs::remove_dir_all(root.join("src")).unwrap();
        assert!(set_staged(&root, &root, "src", true).is_err());
        set_staged(&root, &root, "src/lib.rs", true).unwrap();
        let staged = collect(&root, ReviewDiffSource::Staged);
        assert!(staged.patch.contains("deleted file mode"));
        assert!(set_staged(&root, &root, "src", false).is_err());
        set_staged(&root, &root, "src/lib.rs", false).unwrap();
        assert!(!root.join("src/lib.rs").exists());
        let all = collect(&root, ReviewDiffSource::Uncommitted);
        assert_eq!(all.staged_paths, ["keep"]);
        assert_eq!(all.unstaged_paths, ["src/lib.rs"]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn review_writes_reject_invalid_paths_and_stale_checkouts() {
        let root = repository();
        let child = root.join("child");
        fs::create_dir_all(&child).unwrap();
        git_ok(&child, &["init", "-b", "main"]);
        fs::write(child.join("file"), "child\n").unwrap();
        fs::write(root.join("src/lib.rs"), "edited\n").unwrap();
        let parent_index = fs::read(root.join(".git/index")).unwrap();
        for path in [
            "",
            ".",
            "src",
            "/tmp",
            "src/../src/lib.rs",
            ".git/config",
            "child/file",
        ] {
            assert!(set_staged(&root, &root, path, true).is_err(), "{path}");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("src", root.join("link")).unwrap();
            assert!(set_staged(&root, &root, "link/lib.rs", true).is_err());
            std::os::unix::fs::symlink("child", root.join("alias")).unwrap();
            assert!(set_staged(&root, &root.join("alias"), "file", true).is_err());
        }
        fs::remove_dir_all(child.join(".git")).unwrap();
        assert!(set_staged(&root, &child, "file", true).is_err());
        assert!(
            execute(WorkspaceOperation::CheckoutBranch {
                cwd: child.clone(),
                repository: Some(child.clone()),
                branch: "wrong".into(),
                create: true,
            })
            .is_err()
        );
        assert_eq!(
            git(&root, ["branch", "--show-current"]).unwrap().trim(),
            "main"
        );
        assert!(
            execute(WorkspaceOperation::ReviewCommit {
                expected_revision: None,
                cwd: root.clone(),
                repository: child.clone(),
                message: "must fail".to_owned(),
                push: false
            })
            .is_err()
        );
        assert!(
            execute(WorkspaceOperation::ReviewPush {
                expected_revision: None,
                cwd: root.clone(),
                repository: child,
            })
            .is_err()
        );
        assert_eq!(fs::read(root.join(".git/index")).unwrap(), parent_index);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn review_selects_the_exact_checkout_and_keeps_unborn_children_isolated() {
        use ReviewDiffSource::{Staged, Uncommitted, Unstaged};
        let root = repository();
        let child = root.join("a [child]");
        fs::create_dir_all(child.join("src")).unwrap();
        git_ok(&child, &["init", "-b", "main"]);
        fs::write(root.join("parent.txt"), "parent only\n").unwrap();
        fs::write(child.join("src/staged.txt"), "index version\n").unwrap();
        git_ok(&child, &["add", "src/staged.txt"]);
        fs::write(child.join("src/staged.txt"), "index version\nextra line\n").unwrap();
        fs::write(child.join("new file.txt"), "child only\n").unwrap();
        fs::write(child.join("blob.bin"), b"\0binary").unwrap();
        let parent_index = fs::read(root.join(".git/index")).unwrap();
        let child_index = fs::read(child.join(".git/index")).unwrap();

        let parent = review_in(&root, &root, Uncommitted).unwrap();
        assert_eq!(parent.numstat, "1\t0\tparent.txt\n");
        let all = review_in(&root, &child, Uncommitted).unwrap();
        assert_eq!(numstat_summary(&all.numstat), (3, 3, 0));
        assert!(all.patch.contains("+child only"));
        assert!(all.patch.contains("Binary files"));
        assert!(!all.patch.contains("parent only"));
        let staged = review_in(&root, &child, Staged).unwrap();
        assert_eq!(staged.numstat, "1\t0\tsrc/staged.txt\n");
        assert!(staged.patch.contains("+index version"));
        assert!(!staged.patch.contains("+extra line"));
        let unstaged = review_in(&root, &child, Unstaged).unwrap();
        assert!(unstaged.patch.contains("+extra line"));
        assert!(!unstaged.patch.contains("+index version"));
        assert_eq!(fs::read(root.join(".git/index")).unwrap(), parent_index);
        assert_eq!(fs::read(child.join(".git/index")).unwrap(), child_index);

        // A workspace opened below a repository can select its enclosing
        // checkout, but never a further ancestor or a sibling.
        let subdir = child.join("src");
        assert_eq!(
            review_in(&subdir, &child, Uncommitted).unwrap().numstat,
            all.numstat
        );
        assert!(review_in(&subdir, &root, Uncommitted).is_err());
        assert!(review_in(&root.join("src"), &child, Uncommitted).is_err());
        assert!(review_in(&root, &subdir, Uncommitted).is_err());
        assert_eq!(
            collect(&subdir, Uncommitted).numstat,
            "2\t0\tsrc/staged.txt\n"
        );
        fs::remove_dir_all(child.join(".git")).unwrap();
        assert!(review_in(&root, &child, Uncommitted).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn review_ignores_embedded_checkouts_but_reports_tracked_gitlinks() {
        let root = repository();
        let child = root.join("child");
        fs::create_dir_all(&child).unwrap();
        git_ok(&child, &["init", "-b", "main"]);
        git_ok(&child, &["config", "user.name", "Tests"]);
        git_ok(&child, &["config", "user.email", "launcher@example.com"]);
        git_ok(&child, &["commit", "--allow-empty", "-m", "first"]);
        assert!(
            collect(&root, ReviewDiffSource::Uncommitted)
                .numstat
                .is_empty()
        );
        git_ok(&root, &["add", "child"]);
        let data = collect(&root, ReviewDiffSource::Uncommitted);
        assert!(data.patch.contains("Subproject commit"));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn review_of_a_new_checkout_preserves_links_and_skips_custom_helpers() {
        let root = std::env::temp_dir().join(format!("launcher-review-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        git_ok(&root, &["init", "-b", "main"]);
        fs::write(root.join("file"), "plain text\n").unwrap();
        fs::write(
            root.join(".git/info/attributes"),
            "file filter=custom diff=custom\n",
        )
        .unwrap();
        git_ok(
            &root,
            &[
                "config",
                "filter.custom.clean",
                "echo invoked > invoked; cat",
            ],
        );
        git_ok(&root, &["config", "filter.custom.required", "true"]);
        git_ok(
            &root,
            &[
                "config",
                "diff.custom.textconv",
                "echo invoked > invoked; cat",
            ],
        );
        std::os::unix::fs::symlink("file", root.join("pointer")).unwrap();

        assert!(
            review_in(&root, &root, ReviewDiffSource::Staged)
                .unwrap()
                .numstat
                .is_empty()
        );
        let data = review_in(&root, &root, ReviewDiffSource::Uncommitted).unwrap();
        assert!(data.patch.contains("new file mode 120000"));
        assert!(data.patch.contains("+file\n"));
        assert!(data.patch.contains("+plain text"));
        assert!(!root.join("invoked").exists());
        assert!(!root.join(".git/index").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn last_turn_uses_captured_checkpoints_not_the_live_worktree() {
        let root = repository();
        let session_id = Uuid::new_v4();
        crate::checkpoint::capture_turn(&root, session_id, 0).unwrap();
        fs::write(
            root.join("src/lib.rs"),
            "fn baseline() {}\nfn from_turn() {}\n",
        )
        .unwrap();
        crate::checkpoint::capture_turn(&root, session_id, 1).unwrap();
        fs::write(
            root.join("src/lib.rs"),
            "fn baseline() {}\nfn from_turn() {}\nfn after_turn() {}\n",
        )
        .unwrap();

        let data = collect(
            &root,
            ReviewDiffSource::LastTurn {
                session_id,
                turn_id: Uuid::new_v4(),
                turn_count: 1,
            },
        );
        assert_eq!(numstat_summary(&data.numstat), (1, 1, 0));
        assert!(data.patch.contains("from_turn"));
        assert!(!data.patch.contains("after_turn"));
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn last_turn_review_uses_the_branch_aware_diff_base() {
        let root = repository();
        git_ok(&root, &["switch", "-c", "feature"]);
        fs::write(root.join("feature-only.rs"), "fn feature() {}\n").unwrap();
        git_ok(&root, &["add", "feature-only.rs"]);
        git_ok(
            &root,
            &[
                "-c",
                "user.name=Launcher Tests",
                "-c",
                "user.email=launcher@example.com",
                "commit",
                "-m",
                "feature baseline",
            ],
        );
        git_ok(&root, &["switch", "main"]);
        fs::write(root.join("main-only.rs"), "fn main_only() {}\n").unwrap();
        git_ok(&root, &["add", "main-only.rs"]);
        git_ok(
            &root,
            &[
                "-c",
                "user.name=Launcher Tests",
                "-c",
                "user.email=launcher@example.com",
                "commit",
                "-m",
                "main baseline",
            ],
        );

        let session_id = Uuid::new_v4();
        crate::checkpoint::capture_turn_start(&root, session_id, 1).unwrap();
        git_ok(&root, &["switch", "feature"]);
        fs::write(
            root.join("src/lib.rs"),
            "fn baseline() {}\nfn from_turn() {}\n",
        )
        .unwrap();
        crate::checkpoint::capture_turn(&root, session_id, 1).unwrap();

        let data = collect(
            &root,
            ReviewDiffSource::LastTurn {
                session_id,
                turn_id: Uuid::new_v4(),
                turn_count: 1,
            },
        );
        assert_eq!(numstat_summary(&data.numstat), (1, 1, 0));
        assert!(data.numstat.ends_with("\tsrc/lib.rs\n"));
        fs::remove_dir_all(root).ok();
    }
}
