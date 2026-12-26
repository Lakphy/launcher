//! Daemon-owned workspace filesystem and Git API.
//!
//! Paths in this module always name resources on the daemon host. A client
//! may display them, but must never reinterpret them against its own machine.

use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::repo_sync::{self, Checkout};
use anyhow::{Context as _, anyhow, bail, ensure};
use sha2::{Digest as _, Sha256};

const MAX_HYDRATED_PATCH_BYTES: usize = 32 * 1024 * 1024;

pub use launcher_protocol::workspace::{
    DiscardScope, ReviewDiffData, ReviewDiffSource, WorkingTreeEntry, WorkspaceOperation,
    WorkspaceResult,
};

pub(crate) mod editor_draft;
mod host;
mod picker;

pub fn execute(operation: WorkspaceOperation) -> anyhow::Result<WorkspaceResult> {
    execute_for_client(operation, None)
}

pub(crate) fn execute_for_client(
    operation: WorkspaceOperation,
    client: Option<&crate::server::EventSink>,
) -> anyhow::Result<WorkspaceResult> {
    if client.is_some()
        && matches!(
            &operation,
            WorkspaceOperation::Commit {
                expected_revision: None,
                ..
            } | WorkspaceOperation::ReviewCommit {
                expected_revision: None,
                ..
            } | WorkspaceOperation::Push {
                expected_revision: None,
                ..
            } | WorkspaceOperation::ReviewPush {
                expected_revision: None,
                ..
            }
        )
    {
        bail!("Inspect the Git target before committing or pushing");
    }
    Ok(match operation {
        WorkspaceOperation::AwaitMutation { .. } => bail!("mutation receipts require a daemon"),
        WorkspaceOperation::EnsureProject { .. } => bail!("project registration requires a daemon"),
        WorkspaceOperation::ReadEditorDraft { .. } | WorkspaceOperation::PutEditorDraft { .. } => {
            bail!("editor drafts require a daemon")
        }
        WorkspaceOperation::HostContext => host::context(),
        WorkspaceOperation::OpenPreview { url } => client
            .context("A connected daemon is required")?
            .open_preview(&url)?,
        WorkspaceOperation::ClosePreview { preview_id } => {
            client
                .context("A connected daemon is required")?
                .close_preview(preview_id)?;
            WorkspaceResult::Ack
        }
        WorkspaceOperation::VerifyLocalHost { challenge } => host::verify(challenge)?,
        WorkspaceOperation::BrowseDirectoryPage {
            path,
            query,
            hidden,
            directories_only,
            cursor,
            limit,
        } => picker::browse(
            path,
            query,
            hidden,
            cursor,
            limit,
            picker::View::Legacy { directories_only },
        )?,
        WorkspaceOperation::BrowsePicker {
            path,
            query,
            hidden,
            cursor,
            limit,
            sort,
            descending,
            scope,
        } => picker::browse(
            path,
            query,
            hidden,
            cursor,
            limit,
            picker::View::Picker {
                sort,
                descending,
                scope,
            },
        )?,
        WorkspaceOperation::CreatePickerFolder {
            parent,
            name,
            scope,
        } => picker::create_folder(&parent, &name, scope.as_deref())?,
        WorkspaceOperation::InspectPickerItem {
            parent,
            name,
            scope,
        } => picker::inspect_item(&parent, &name, scope.as_deref())?,
        WorkspaceOperation::PickerThumbnails {
            parent,
            names,
            scope,
        } => picker::thumbnails(&parent, &names, scope.as_deref())?,
        WorkspaceOperation::ResolveResource {
            root,
            base,
            path,
            image,
        } => host::resolve(&root, base.as_deref(), &path, image)?,
        WorkspaceOperation::SaveAs {
            root,
            relative_path,
            content,
            expected_version,
        } => host::save_as(
            &root,
            &relative_path,
            &content,
            expected_version.as_deref(),
            None,
        )?,
        WorkspaceOperation::SavePickerCopy {
            root,
            relative_path,
            source,
            content,
            expected_version,
        } => host::save_as(
            &root,
            &relative_path,
            &content,
            expected_version.as_deref(),
            Some(&source),
        )?,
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
        } => {
            let path = resolve_workspace_path(&root, &relative_path)?;
            let target = host::checked_path(&root, &path)?;
            let content = read_editor_text(&target)?;
            let version = file_version(&target, &content);
            if let Some(client) = client {
                client.remember_file_version(path, &version);
            }
            WorkspaceResult::TextFile {
                content,
                version: Some(version),
            }
        }
        WorkspaceOperation::WriteTextFile {
            root,
            relative_path,
            content,
            expected_version,
        } => {
            let path = resolve_workspace_path(&root, &relative_path)?;
            host::checked_path(&root, &path)?;
            let legacy = expected_version.is_none();
            let expected = expected_version
                .or_else(|| client?.observed_file_version(&path))
                .context("No file version available. Reopen the file before saving.")?;
            let version = save_editor_text(&path, &content, &expected)?;
            if let Some(client) = client {
                client.remember_file_version(path, &version);
            }
            if legacy {
                WorkspaceResult::Ack
            } else {
                WorkspaceResult::TextFileWritten { version }
            }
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
        } => crate::git_commit::commit_and_push(
            &repo_sync::root(&cwd)?,
            &message,
            include_unstaged.then_some(cwd.as_path()),
            push,
            expected_revision.as_deref(),
        )?,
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
        WorkspaceOperation::PrepareDiscard {
            cwd,
            repository,
            relative_path,
            scope,
        } => {
            let root = review_repository(&cwd, &repository)?;
            let checkout = Checkout::open(&root)?;
            let (revision, paths) = discard_plan(&checkout, relative_path.as_deref(), scope)?;
            WorkspaceResult::DiscardPlan {
                revision,
                paths: paths.into_iter().map(|(name, _)| name).collect(),
            }
        }
        WorkspaceOperation::DiscardReviewFile {
            cwd,
            repository,
            relative_path,
            scope,
            expected_revision,
        } => {
            let root = review_repository(&cwd, &repository)?;
            discard_checked(
                &root,
                Some(&relative_path),
                scope,
                expected_revision,
                client.is_some(),
            )?;
            WorkspaceResult::Ack
        }
        WorkspaceOperation::DiscardRepositoryChanges {
            cwd,
            repository,
            scope,
            expected_revision,
        } => {
            let root = review_repository(&cwd, &repository)?;
            discard_checked(&root, None, scope, expected_revision, client.is_some())?;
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
            )?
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
    ensure!(root.is_absolute(), "Workspace root must be absolute");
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

const MAX_EDITOR_BYTES: usize = launcher_protocol::MAX_WIRE_MESSAGE_BYTES;

fn read_editor_text(path: &Path) -> std::io::Result<String> {
    crate::fs_ext::read_file_bounded(path, MAX_EDITOR_BYTES as u64)
}

fn file_version(target: &Path, content: &str) -> String {
    // Bind to the resolved target as well: repointing a symlink to a file with
    // identical text must not authorize overwriting that other file.
    let mut digest = Sha256::new();
    digest.update(target.as_os_str().as_encoded_bytes());
    digest.update([0]);
    digest.update(content.as_bytes());
    format!("{:x}", digest.finalize())
}

fn save_editor_text(path: &Path, content: &str, expected: &str) -> anyhow::Result<String> {
    use std::hash::{DefaultHasher, Hash as _, Hasher as _};

    ensure!(content.len() <= MAX_EDITOR_BYTES, "File too large to save");
    let target = fs::canonicalize(path)?;
    // Serialize compare-and-replace across connections, including aliases of
    // one file. Fixed stripes avoid retaining a lock for every file ever seen.
    static SAVES: [parking_lot::Mutex<()>; 64] = [const { parking_lot::Mutex::new(()) }; 64];
    let mut hash = DefaultHasher::new();
    target.hash(&mut hash);
    let _save = SAVES[hash.finish() as usize % SAVES.len()].lock();

    let current = read_editor_text(&target)?;
    let version = file_version(&target, content);
    if current == content {
        // A retry after losing the save response needs no disk mutation.
        return Ok(version);
    }
    const CONFLICT: &str = "File changed on disk. Copy your edits before reopening the file.";
    ensure!(file_version(&target, &current) == expected, CONFLICT);
    // Replacement only needs directory permissions. Respect file permissions
    // as well, as a direct write would, without truncating the original.
    ensure!(
        !fs::metadata(&target)?.permissions().readonly(),
        "File is read-only"
    );
    fs::OpenOptions::new().write(true).open(&target)?;
    crate::fs_ext::atomic_write_file_checked(&target, content.as_bytes(), false, || {
        if fs::canonicalize(path)? != target || read_editor_text(&target)? != current {
            return Err(std::io::Error::other(CONFLICT));
        }
        Ok(())
    })?;
    Ok(version)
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
                if name == ".git" || crate::fs_ext::is_write_temp(&name) {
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
            if crate::fs_ext::is_write_temp(&name) {
                return None;
            }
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

fn validate_review_file_path<'a>(
    root: &Path,
    relative: &'a Path,
) -> anyhow::Result<(&'a str, PathBuf)> {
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
    Ok((name, file))
}

fn set_review_file_staged(root: &Path, relative: &Path, staged: bool) -> anyhow::Result<()> {
    let invalid = "expected a single file in the selected repository";
    let (name, _file) = validate_review_file_path(root, relative)?;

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

fn entry_matches_regular_or_symlink(entry: &[u8], expected_path: &[u8]) -> bool {
    let Some(tab) = entry.iter().position(|&byte| byte == b'\t') else {
        return false;
    };
    let meta = &entry[..tab];
    let path = &entry[tab + 1..];
    path == expected_path && (meta.starts_with(b"100") || meta.starts_with(b"120"))
}

fn file_fingerprint(path: &Path, deadline: Instant) -> anyhow::Result<[u8; 32]> {
    let mut hash = Sha256::new();
    match path.symlink_metadata() {
        Ok(meta) if meta.is_symlink() => {
            hash.update(b"link");
            hash.update(fs::read_link(path)?.as_os_str().as_encoded_bytes());
        }
        Ok(meta) if meta.is_file() => {
            hash.update(b"file");
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt as _;
                hash.update(meta.mode().to_be_bytes());
            }
            let mut file = fs::File::open(path)?;
            let mut chunk = [0; 65536];
            loop {
                ensure!(
                    Instant::now() < deadline,
                    "Timed out verifying changed files"
                );
                let n = file.read(&mut chunk)?;
                if n == 0 {
                    break;
                }
                hash.update(&chunk[..n]);
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => hash.update(b"deleted"),
        _ => bail!("Cannot safely verify this file"),
    }
    Ok(hash.finalize().into())
}

type DiscardTargets = Vec<(String, [u8; 32])>;

fn discard_plan(
    checkout: &Checkout<'_>,
    relative: Option<&Path>,
    scope: DiscardScope,
) -> anyhow::Result<(String, DiscardTargets)> {
    change_plan(checkout, relative, scope, None)
}

// The same host-side proof binds both discard and automatic staging to
// exact paths and bytes, including untracked files and deleted entries.
pub(crate) fn staging_plan(
    checkout: &Checkout<'_>,
    pathspec: &str,
) -> anyhow::Result<(String, Vec<u8>)> {
    let (revision, targets) = change_plan(checkout, None, DiscardScope::Unstaged, Some(pathspec))?;
    let mut paths = Vec::new();
    for (name, _) in targets {
        paths.extend_from_slice(b":(literal)");
        paths.extend_from_slice(name.as_bytes());
        paths.push(0);
    }
    Ok((revision, paths))
}

fn change_plan(
    checkout: &Checkout<'_>,
    relative: Option<&Path>,
    scope: DiscardScope,
    staging_scope: Option<&str>,
) -> anyhow::Result<(String, DiscardTargets)> {
    let mut command = checkout.command();
    if staging_scope.is_none() {
        command.arg("--literal-pathspecs");
    }
    command.args([
        "--no-optional-locks",
        "status",
        "--porcelain=v2",
        "-z",
        "--branch",
        "--no-renames",
        "--untracked-files=all",
        "--ignore-submodules=none",
        "--",
    ]);
    if let Some(pathspec) = staging_scope {
        command.args([pathspec, crate::fs_ext::exclude_write_temps()]);
    }
    if let Some(relative) = relative {
        validate_review_file_path(checkout.root, relative)?;
        command.arg(relative);
    }
    let (status, output) = crate::repo_status::output(&mut command, checkout.deadline)?;
    ensure!(status.success(), "Failed to inspect Git changes");
    let mut hash = Sha256::new();
    hash.update(checkout.root.as_os_str().as_encoded_bytes());
    hash.update([0, scope as u8, relative.is_some() as u8]);
    if let Some(pathspec) = staging_scope {
        hash.update(pathspec.as_bytes());
        hash.update([0]);
    }
    hash.update(&output);
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    for line in output.split(|b| *b == 0).filter(|l| !l.is_empty()) {
        let path = match line.first() {
            Some(b'#') => continue,
            Some(b'?') => &line[2..],
            Some(b'1') => {
                if scope == DiscardScope::Unstaged && line.get(3) == Some(&b'.') {
                    continue;
                }
                line.splitn(9, |b| *b == b' ')
                    .nth(8)
                    .context("Invalid Git status")?
            }
            _ => bail!("Resolve conflicting changes before continuing"),
        };
        let name = std::str::from_utf8(path)?;
        // An untracked nested repository is a directory marker, never a deletion target.
        if !seen.insert(name)
            || name.ends_with('/')
            || name
                .rsplit('/')
                .next()
                .is_some_and(crate::fs_ext::is_write_temp)
        {
            continue;
        }
        let (_, file) = validate_review_file_path(checkout.root, Path::new(name))?;
        let fingerprint = file_fingerprint(&file, checkout.deadline)?;
        hash.update(fingerprint);
        paths.push((name.to_owned(), fingerprint));
    }
    if let Some(selected) = relative {
        ensure!(
            paths.len() == 1 && Path::new(&paths[0].0) == selected,
            "Selected file changed. Refresh the review."
        );
    }
    Ok((format!("{:x}", hash.finalize()), paths))
}

fn discard_checked(
    root: &Path,
    relative: Option<&Path>,
    scope: DiscardScope,
    expected: Option<String>,
    from_client: bool,
) -> anyhow::Result<()> {
    let checkout = Checkout::open(root)?;
    let _write = checkout.begin_write()?;
    let (revision, targets) = discard_plan(&checkout, relative, scope)?;
    ensure!(
        (!from_client && expected.is_none()) || expected.as_ref() == Some(&revision),
        "Changes or branch changed after confirmation. Refresh and confirm again."
    );
    // Never reset or clean an entire tree: even a file created after the
    // revision check must not become a target of this operation.
    for (name, fingerprint) in targets {
        discard_review_file(&checkout, Path::new(&name), scope, fingerprint)?;
    }
    Ok(())
}

fn discard_review_file(
    checkout: &Checkout<'_>,
    relative: &Path,
    scope: DiscardScope,
    fingerprint: [u8; 32],
) -> anyhow::Result<()> {
    let invalid = "expected a single file in the selected repository";
    let (name, file) = validate_review_file_path(checkout.root, relative)?;
    let has_head = match checkout
        .run(&["rev-parse", "--verify", "--quiet", "HEAD"])?
        .status
        .code()
    {
        Some(0) => true,
        Some(1) => false,
        _ => bail!("Could not inspect Git HEAD"),
    };
    let in_head = if has_head {
        let tree = checkout.run(&["--literal-pathspecs", "ls-tree", "-z", "HEAD", "--", name])?;
        ensure!(tree.status.success(), "Could not inspect committed files");
        let entries: Vec<_> = tree
            .stdout
            .split(|&byte| byte == 0)
            .filter(|entry| !entry.is_empty())
            .collect();
        ensure!(
            entries.is_empty()
                || (entries.len() == 1
                    && entry_matches_regular_or_symlink(entries[0], name.as_bytes())),
            invalid
        );
        !entries.is_empty()
    } else {
        false
    };

    let stage_list = checkout.run(&[
        "--literal-pathspecs",
        "ls-files",
        "--stage",
        "-z",
        "--",
        name,
    ])?;
    ensure!(
        stage_list.status.success(),
        "Could not inspect the Git index"
    );
    let in_index = {
        let entries: Vec<_> = stage_list
            .stdout
            .split(|&byte| byte == 0)
            .filter(|entry| !entry.is_empty())
            .collect();
        ensure!(
            entries
                .iter()
                .all(|entry| entry_matches_regular_or_symlink(entry, name.as_bytes())),
            invalid
        );
        !entries.is_empty()
    };

    let others = checkout.run(&[
        "--literal-pathspecs",
        "ls-files",
        "--others",
        "--exclude-standard",
        "-z",
        "--",
        name,
    ])?;
    ensure!(others.status.success(), "Could not inspect untracked files");
    let is_untracked = others.stdout.strip_suffix(&[0]) == Some(name.as_bytes());

    // Refuse ignored or unrelated files.
    ensure!(in_head || in_index || is_untracked, invalid);

    ensure!(
        file_fingerprint(&file, checkout.deadline)? == fingerprint,
        "File changed while discarding"
    );
    let remove_working_file = || -> anyhow::Result<()> {
        ensure!(
            file_fingerprint(&file, checkout.deadline)? == fingerprint,
            "File changed while discarding"
        );
        match file.symlink_metadata() {
            Ok(metadata) => {
                ensure!(metadata.is_file() || metadata.is_symlink(), invalid);
                fs::remove_file(&file).context("could not discard file changes")?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(())
    };

    match scope {
        DiscardScope::All => {
            if in_head {
                let result = checkout.run(&[
                    "-c",
                    "submodule.recurse=false",
                    "--literal-pathspecs",
                    "checkout",
                    "--no-recurse-submodules",
                    "--force",
                    "HEAD",
                    "--",
                    name,
                ])?;
                ensure!(result.status.success(), "could not discard file changes");
            } else {
                if in_index {
                    let result = checkout.run(&[
                        "--literal-pathspecs",
                        "rm",
                        "--cached",
                        "-f",
                        "--quiet",
                        "--",
                        name,
                    ])?;
                    ensure!(result.status.success(), "could not discard file changes");
                }
                remove_working_file()?;
            }
        }
        DiscardScope::Unstaged => {
            if in_index {
                let result = checkout.run(&[
                    "-c",
                    "submodule.recurse=false",
                    "--literal-pathspecs",
                    "checkout",
                    "--no-recurse-submodules",
                    "--force",
                    "--",
                    name,
                ])?;
                ensure!(result.status.success(), "could not discard file changes");
            } else if is_untracked {
                remove_working_file()?;
            } else {
                bail!(invalid);
            }
        }
    }
    Ok(())
}

fn changed_names(
    cwd: &Path,
    from: &str,
    to: &str,
    deadline: Instant,
) -> anyhow::Result<Vec<String>> {
    let (status, output) = crate::repo_status::output(
        crate::repo_status::git(cwd).args([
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
        ]),
        deadline,
    )?;
    ensure!(status.success(), "could not inspect the Git index");
    Ok(output
        .split(|&byte| byte == 0)
        .filter(|name| !name.is_empty())
        // A lossy conversion must never target a different file.
        .filter_map(|name| std::str::from_utf8(name).ok().map(str::to_owned))
        .collect())
}

fn collect_review_diff(cwd: &Path, source: ReviewDiffSource) -> anyhow::Result<ReviewDiffData> {
    // One budget for all Git reads, including both patch attempts and the
    // private index. A slow checkout cannot renew it at each subprocess.
    let deadline = Instant::now() + Duration::from_secs(30);
    ensure_repository(cwd, deadline)?;
    let range = resolve_diff_range(cwd, source, deadline)?;
    let (status, stats) =
        crate::repo_status::output(&mut diff_command(cwd, &range, "--numstat"), deadline)?;
    ensure!(status.success(), "could not read Git diff summary");
    let numstat = diff_text(stats);
    let (staged_paths, unstaged_paths) = match &range.index_tree {
        Some(index) => (
            changed_names(cwd, &range.from, index, deadline)?,
            changed_names(cwd, index, &range.to, deadline)?,
        ),
        None => (Vec::new(), Vec::new()),
    };
    let (patch, complete_context) = review_patch(cwd, &range, MAX_HYDRATED_PATCH_BYTES, deadline)?;
    Ok(ReviewDiffData {
        source,
        numstat,
        patch,
        complete_context,
        staged_paths,
        unstaged_paths,
    })
}

fn resolve_diff_range(
    cwd: &Path,
    source: ReviewDiffSource,
    deadline: Instant,
) -> anyhow::Result<DiffRange> {
    let head = match resolve_head(cwd, deadline)? {
        Some(head) => head,
        None => empty_tree(cwd, deadline)?,
    };
    Ok(match source {
        ReviewDiffSource::Uncommitted | ReviewDiffSource::Unstaged | ReviewDiffSource::Staged => {
            local_review_range(cwd, source, head, deadline)?
        }
        ReviewDiffSource::Committed => DiffRange {
            index_tree: None,
            from: branch_base(cwd, deadline)?,
            to: head,
        },
        ReviewDiffSource::Branch => {
            local_review_range(cwd, source, branch_base(cwd, deadline)?, deadline)?
        }
    })
}

// New repositories can use either SHA-1 or SHA-256. Compute the empty
// tree with the repository's object format, without writing a placeholder.
fn empty_tree(cwd: &Path, deadline: Instant) -> anyhow::Result<String> {
    Ok(
        git(cwd, ["hash-object", "-t", "tree", "--stdin"], deadline)?
            .trim()
            .to_owned(),
    )
}

fn branch_base(cwd: &Path, deadline: Instant) -> anyhow::Result<String> {
    let Some(snapshot) = crate::git_branch::inspect_until(cwd, deadline)? else {
        bail!("the workspace is not a Git repository");
    };
    let Some(head) = resolve_head(cwd, deadline)? else {
        return empty_tree(cwd, deadline);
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
    let output = git(
        cwd,
        ["merge-base", "HEAD", default_branch.as_str()],
        deadline,
    )?;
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
    deadline: Instant,
) -> anyhow::Result<DiffRange> {
    let directory = git(cwd, ["rev-parse", "--absolute-git-dir"], deadline)?;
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
            let (status, output) =
                crate::repo_status::output(command().arg("write-tree"), deadline)?;
            ensure!(status.success(), "could not snapshot the Git index");
            Ok(String::from_utf8(output)?.trim().to_owned())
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
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .context("git command timed out")?;
        let output = crate::command_env::run_capture_with_input(
            command().args(repo_sync::ADD_ARGS),
            remaining,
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
    let mut command = crate::repo_status::git(cwd);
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
        .args(["--", "."]);
    command
}

fn diff_text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes)
        .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned())
}

fn review_patch(
    cwd: &Path,
    range: &DiffRange,
    limit: usize,
    deadline: Instant,
) -> anyhow::Result<(String, bool)> {
    for (mode, full) in [("--unified=2147483647", true), ("--unified=3", false)] {
        // Closing stdout at the limit can cause SIGPIPE. Only accept that
        // nonzero exit when the reader actually saw the extra byte. The runner
        // also enforces the deadline if Git closes its pipes before exiting.
        let (status, mut bytes) = crate::repo_status::run(
            &mut diff_command(cwd, range, mode),
            deadline,
            move |reader| {
                let mut bytes = Vec::new();
                reader.take(limit as u64 + 1).read_to_end(&mut bytes)?;
                Ok(bytes)
            },
        )?;
        if bytes.len() > limit {
            if full {
                continue;
            }
            // Keep complete lines; the numstat summary remains intact.
            bytes.truncate(limit);
            bytes.truncate(bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1));
        } else {
            ensure!(status.success(), "could not generate Git diff");
        }
        return Ok((diff_text(bytes), full));
    }
    unreachable!("the compact diff always returns a result")
}

fn ensure_repository(cwd: &Path, deadline: Instant) -> anyhow::Result<()> {
    let (status, output) = crate::repo_status::output(
        crate::repo_status::git(cwd).args(["rev-parse", "--is-inside-work-tree"]),
        deadline,
    )?;
    ensure!(
        status.success() && output.trim_ascii() == b"true",
        "the workspace is not a Git repository"
    );
    Ok(())
}

fn resolve_head(cwd: &Path, deadline: Instant) -> anyhow::Result<Option<String>> {
    let (status, output) = crate::repo_status::output(
        crate::repo_status::git(cwd).args(["rev-parse", "--verify", "HEAD^{commit}"]),
        deadline,
    )?;
    if status.success() && !output.trim_ascii().is_empty() {
        Ok(Some(String::from_utf8(output)?.trim().to_owned()))
    } else {
        Ok(None)
    }
}

fn git<I, S>(cwd: &Path, args: I, deadline: Instant) -> anyhow::Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let (status, output) =
        crate::repo_status::output(crate::repo_status::git(cwd).args(args), deadline)?;
    ensure!(status.success(), "git exited with {status}");
    Ok(String::from_utf8(output)?)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use uuid::Uuid;

    fn git_ok(cwd: &Path, args: &[&str]) {
        let _ = crate::test_git::run(cwd, args);
    }

    fn repository() -> PathBuf {
        let root = std::env::temp_dir().join(format!("launcher-workspace-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        crate::test_git::init_repo(&root, "main");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/lib.rs"), "fn baseline() {}\n").unwrap();
        git_ok(&root, &["add", "."]);
        git_ok(&root, &["commit", "-m", "baseline"]);
        root
    }

    #[test]
    fn discard_confirmation_is_bound_to_the_contents_and_exact_list() {
        let root = repository();
        let file = root.join("src/lib.rs");
        fs::write(&file, "first").unwrap();
        let prepare = || {
            let checkout = Checkout::open(&root).unwrap();
            discard_plan(&checkout, None, DiscardScope::All).unwrap().0
        };
        let apply =
            |revision| discard_checked(&root, None, DiscardScope::All, Some(revision), true);
        let plan = prepare();
        fs::write(&file, "other").unwrap();
        assert!(apply(plan).is_err());
        let plan = prepare();
        fs::write(root.join("new file.txt"), "new").unwrap();
        assert!(apply(plan).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "other");
        assert_eq!(
            fs::read_to_string(root.join("new file.txt")).unwrap(),
            "new"
        );
        apply(prepare()).unwrap();
        assert!(!root.join("new file.txt").exists());
        assert_eq!(fs::read_to_string(&file).unwrap(), "fn baseline() {}\n");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn host_pages_and_resources_are_scoped_to_the_requested_directory() {
        let root = std::env::temp_dir().join(format!("launcher-browser-{}", Uuid::new_v4()));
        let dir = root.join("project");
        fs::create_dir_all(&dir).unwrap();
        for name in ["a", "b", "c", ".hidden"] {
            fs::write(dir.join(name), "file").unwrap();
        }
        let page = |cursor, hidden| {
            execute(WorkspaceOperation::BrowseDirectoryPage {
                path: Some(dir.clone()),
                query: String::new(),
                hidden,
                directories_only: false,
                cursor,
                limit: 2,
            })
        };
        let WorkspaceResult::DirectoryPage {
            entries,
            next_cursor,
            ..
        } = page(None, false).unwrap()
        else {
            panic!()
        };
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "a");
        let WorkspaceResult::DirectoryPage {
            entries,
            next_cursor,
            ..
        } = page(next_cursor, false).unwrap()
        else {
            panic!()
        };
        assert_eq!(entries[0].name, "c");
        assert!(next_cursor.is_none());
        let WorkspaceResult::DirectoryPage { next_cursor, .. } = page(None, false).unwrap() else {
            panic!()
        };
        assert!(page(next_cursor, true).is_err());
        fs::write(root.join("outside"), "secret").unwrap();
        assert!(host::resolve(&dir, None, Path::new("../outside"), false).is_err());
        assert!(host::resolve(&dir, None, Path::new("a"), true).is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("outside"), dir.join("alias")).unwrap();
            assert!(host::resolve(&dir, None, Path::new("alias"), false).is_err());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn host_save_as_requires_the_confirmed_version_before_replacement() {
        let (dir, _) = editor_fixture();
        let save = |text, version| host::save_as(&dir, Path::new("new"), text, version, None);
        assert!(matches!(
            save("first", None).unwrap(),
            WorkspaceResult::TextFileWritten { .. }
        ));
        let WorkspaceResult::FileExists { version } = save("second", None).unwrap() else {
            panic!()
        };
        assert_eq!(fs::read_to_string(dir.join("new")).unwrap(), "first");
        fs::write(dir.join("new"), "external").unwrap();
        assert!(save("second", Some(&version)).is_err());
        assert_eq!(fs::read_to_string(dir.join("new")).unwrap(), "external");
        fs::remove_dir_all(dir).unwrap();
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
        .unwrap();
        assert!(matches!(
            error,
            WorkspaceResult::CommitPushFailed {
                target_changed: false
            }
        ));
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
        crate::test_git::init_repo(&child, "feature");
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
    fn editors_cannot_resolve_a_relative_workspace_against_daemon_cwd() {
        assert!(resolve_workspace_path(Path::new("project"), Path::new("src/main.rs")).is_err());
    }

    fn editor_fixture() -> (PathBuf, String) {
        let root = std::env::temp_dir().join(format!("launcher-save-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("file"), "original").unwrap();
        let WorkspaceResult::TextFile {
            version: Some(version),
            ..
        } = execute(WorkspaceOperation::ReadTextFile {
            root: root.clone(),
            relative_path: "file".into(),
        })
        .unwrap()
        else {
            panic!("expected a versioned read")
        };
        (root, version)
    }

    #[test]
    fn editor_save_rejects_stale_unobserved_or_deleted_files() {
        let (root, version) = editor_fixture();
        let path = root.join("file");
        let save = |content: &str, expected_version| {
            execute(WorkspaceOperation::WriteTextFile {
                root: root.clone(),
                relative_path: "file".into(),
                content: content.to_owned(),
                expected_version,
            })
        };
        assert!(save("unchecked", None).is_err());
        fs::write(&path, "external").unwrap();
        for text in ["original", "local edit"] {
            assert!(save(text, Some(version.clone())).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), "external");
        }
        fs::remove_file(&path).unwrap();
        assert!(save("local edit", Some(version)).is_err());
        assert!(!path.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn editor_concurrent_saves_commit_once_and_return_the_next_version() {
        let (root, version) = editor_fixture();
        let path = root.join("file");
        let save = |content: &str| {
            execute(WorkspaceOperation::WriteTextFile {
                root: root.clone(),
                relative_path: "file".into(),
                content: content.to_owned(),
                expected_version: Some(version.clone()),
            })
        };
        let (a, b) = std::thread::scope(|scope| {
            let a = scope.spawn(|| save("a"));
            let b = scope.spawn(|| save("b"));
            (a.join().unwrap(), b.join().unwrap())
        });
        assert_ne!(a.is_ok(), b.is_ok());
        let winner = if a.is_ok() { "a" } else { "b" };
        let WorkspaceResult::TextFileWritten { version: next } = a.or(b).unwrap() else {
            panic!("expected a versioned save")
        };
        assert_eq!(fs::read_to_string(&path).unwrap(), winner);
        assert!(save(winner).is_ok(), "retry should be idempotent");
        save_editor_text(&path, "next edit", &next).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "next edit");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn editor_saves_a_long_filename_without_extending_it_for_the_temp_file() {
        let (root, _) = editor_fixture();
        let path = root.join("x".repeat(230));
        fs::write(&path, "original").unwrap();
        let version = file_version(&path.canonicalize().unwrap(), "original");
        save_editor_text(&path, "edit", &version).unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), "edit");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pending_editor_data_is_hidden_from_git_and_lists_but_similar_user_files_are_not() {
        let root = repository();
        let src = root.join("src");
        let user_file = ".launcher-tmp-user-0000000000000000";
        fs::write(root.join(".gitignore"), "src/.env\n").unwrap();
        fs::write(src.join(user_file), "user file\n").unwrap();
        let path = src.join(".env");
        fs::write(&path, "old").unwrap();

        crate::fs_ext::atomic_write_file_checked(&path, b"pending", false, || {
            let temp = fs::read_dir(&src)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .find(|name| crate::fs_ext::is_write_temp(name))
                .unwrap();
            for entries in [
                list_tree(&src, &HashSet::new()),
                list_directory(&src).unwrap(),
            ] {
                assert!(!entries.iter().any(|entry| entry.name == temp));
                assert!(entries.iter().any(|entry| entry.name == user_file));
                assert!(entries.iter().any(|entry| entry.name == ".env"));
            }
            let assert_listing = |listing: &str| {
                assert!(!listing.contains(&temp));
                assert!(listing.contains(user_file));
            };
            let listing =
                |args: &[&str]| git(&root, args, Instant::now() + Duration::from_secs(10)).unwrap();
            let review = collect(&root, ReviewDiffSource::Uncommitted);
            assert_listing(&review.numstat);
            Checkout::open(&root).unwrap().add_changes(".").unwrap();
            assert_listing(&listing(&["ls-files", "--cached"]));
            Ok(())
        })
        .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "pending");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn editor_failed_publication_keeps_original_and_cleans_temp() {
        let (root, _) = editor_fixture();
        let path = root.join("file");
        let result = crate::fs_ext::atomic_write_file_checked(&path, b"edit", false, || {
            Err(std::io::Error::other("simulated failure before rename"))
        });
        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn editor_preserves_permissions_and_symlinks() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let (root, version) = editor_fixture();
        let path = root.join("file");
        let alias = root.join("alias");
        symlink(&path, &alias).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o775)).unwrap();
        let next = save_editor_text(&alias, "edit", &version).unwrap();
        assert!(alias.is_symlink());
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o775
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        assert!(save_editor_text(&path, "readonly", &next).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "edit");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn file_reader_keeps_the_complete_disk_content() {
        let root = std::env::temp_dir().join(format!("launcher-editor-file-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let content = "line\n".repeat(10_000);
        fs::write(root.join("large.txt"), &content).unwrap();

        let WorkspaceResult::TextFile {
            content: restored, ..
        } = execute(WorkspaceOperation::ReadTextFile {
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
    fn review_metadata_and_patch_do_not_extend_an_expired_deadline() {
        let cwd = Path::new("missing-workspace");
        let deadline = Instant::now();
        let range = DiffRange {
            from: "HEAD".into(),
            to: "HEAD".into(),
            index_tree: None,
        };
        for error in [
            ensure_repository(cwd, deadline).unwrap_err(),
            resolve_head(cwd, deadline).unwrap_err(),
            changed_names(cwd, "HEAD", "HEAD", deadline).unwrap_err(),
            review_patch(cwd, &range, 512, deadline).unwrap_err(),
        ] {
            assert_eq!(error.to_string(), "git command timed out");
        }
    }

    #[test]
    fn review_patch_falls_back_and_bounds_even_compact_output() {
        let root = repository();
        let file = root.join("src/lib.rs");
        fs::write(&file, "same\n".repeat(5000)).unwrap();
        let worktree = || {
            resolve_diff_range(
                &root,
                ReviewDiffSource::Uncommitted,
                Instant::now() + Duration::from_secs(10),
            )
            .unwrap()
            .to
        };
        let from = worktree();
        fs::write(&file, format!("{}changed\n", "same\n".repeat(5000))).unwrap();
        let to = worktree();
        let (patch, full) = review_patch(
            &root,
            &DiffRange {
                from: from.clone(),
                to,
                index_tree: None,
            },
            512,
            Instant::now() + Duration::from_secs(10),
        )
        .unwrap();
        assert!(!full && patch.contains("+changed") && patch.len() <= 512);
        fs::write(&file, "新内容\n".repeat(5000)).unwrap();
        let to = worktree();
        let (patch, full) = review_patch(
            &root,
            &DiffRange {
                from,
                to,
                index_tree: None,
            },
            512,
            Instant::now() + Duration::from_secs(10),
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
        crate::test_git::init_repo(&child, "main");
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
        crate::test_git::init_repo(&child, "main");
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
            git(
                &root,
                ["branch", "--show-current"],
                Instant::now() + Duration::from_secs(10)
            )
            .unwrap()
            .trim(),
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
        crate::test_git::init_repo(&child, "main");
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
        crate::test_git::init_repo(&child, "main");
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
        crate::test_git::init_repo(&root, "main");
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
    fn discard_review_file_reverts_tracked_staged_deleted_and_untracked_files() {
        let root = repository();
        let original = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        fs::write(root.join(".gitignore"), "ignored.log\n").unwrap();
        git_ok(&root, &["add", ".gitignore"]);
        git_ok(
            &root,
            &[
                "-c",
                "user.name=Launcher Tests",
                "-c",
                "user.email=launcher@example.com",
                "commit",
                "-m",
                "add gitignore",
            ],
        );
        fs::write(root.join("ignored.log"), "secret\n").unwrap();

        // Partially staged file: Unstaged discard preserves staged index, All discard reverts to HEAD.
        fs::write(root.join("src/lib.rs"), "staged\n").unwrap();
        git_ok(&root, &["add", "src/lib.rs"]);
        fs::write(root.join("src/lib.rs"), "staged\nunstaged\n").unwrap();

        execute(WorkspaceOperation::DiscardReviewFile {
            expected_revision: None,
            cwd: root.clone(),
            repository: root.clone(),
            relative_path: "src/lib.rs".into(),
            scope: DiscardScope::Unstaged,
        })
        .unwrap();
        assert_eq!(
            fs::read_to_string(root.join("src/lib.rs")).unwrap(),
            "staged\n"
        );

        execute(WorkspaceOperation::DiscardReviewFile {
            expected_revision: None,
            cwd: root.clone(),
            repository: root.clone(),
            relative_path: "src/lib.rs".into(),
            scope: DiscardScope::All,
        })
        .unwrap();
        assert_eq!(
            fs::read_to_string(root.join("src/lib.rs")).unwrap(),
            original
        );
        assert!(
            collect(&root, ReviewDiffSource::Uncommitted)
                .numstat
                .is_empty()
        );

        // Deleted tracked file (with missing parent dir) is restored.
        fs::remove_dir_all(root.join("src")).unwrap();
        execute(WorkspaceOperation::DiscardReviewFile {
            expected_revision: None,
            cwd: root.clone(),
            repository: root.clone(),
            relative_path: "src/lib.rs".into(),
            scope: DiscardScope::All,
        })
        .unwrap();
        assert_eq!(
            fs::read_to_string(root.join("src/lib.rs")).unwrap(),
            original
        );

        // Untracked and newly-staged files are removed from index and disk.
        fs::write(root.join("untracked.txt"), "temp\n").unwrap();
        fs::write(root.join("new-staged.txt"), "added\n").unwrap();
        git_ok(&root, &["add", "new-staged.txt"]);
        execute(WorkspaceOperation::DiscardReviewFile {
            expected_revision: None,
            cwd: root.clone(),
            repository: root.clone(),
            relative_path: "untracked.txt".into(),
            scope: DiscardScope::Unstaged,
        })
        .unwrap();
        assert!(!root.join("untracked.txt").exists());
        execute(WorkspaceOperation::DiscardReviewFile {
            expected_revision: None,
            cwd: root.clone(),
            repository: root.clone(),
            relative_path: "new-staged.txt".into(),
            scope: DiscardScope::All,
        })
        .unwrap();
        assert!(!root.join("new-staged.txt").exists());
        assert!(
            collect(&root, ReviewDiffSource::Uncommitted)
                .numstat
                .is_empty()
        );

        // Ignored files cannot be deleted via discard.
        assert!(
            execute(WorkspaceOperation::DiscardReviewFile {
                expected_revision: None,
                cwd: root.clone(),
                repository: root.clone(),
                relative_path: "ignored.log".into(),
                scope: DiscardScope::All,
            })
            .is_err()
        );
        assert!(root.join("ignored.log").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn discard_repository_changes_preserves_ignored_files_and_nested_repositories() {
        let root = repository();
        let original = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        fs::write(root.join(".gitignore"), "ignored.txt\n").unwrap();
        git_ok(&root, &["add", ".gitignore"]);
        git_ok(
            &root,
            &[
                "-c",
                "user.name=Launcher Tests",
                "-c",
                "user.email=launcher@example.com",
                "commit",
                "-m",
                "add gitignore",
            ],
        );

        let child = root.join("nested-repo");
        fs::create_dir_all(&child).unwrap();
        crate::test_git::init_repo(&child, "main");
        fs::write(child.join("child.txt"), "keep child\n").unwrap();
        fs::write(root.join("ignored.txt"), "keep ignored\n").unwrap();

        fs::write(root.join("src/lib.rs"), "staged\n").unwrap();
        git_ok(&root, &["add", "src/lib.rs"]);
        fs::write(root.join("src/lib.rs"), "staged\nunstaged\n").unwrap();
        fs::write(root.join("stray.txt"), "remove me\n").unwrap();

        // Unstaged discard keeps staged changes, removes stray untracked, preserves child & ignored.
        execute(WorkspaceOperation::DiscardRepositoryChanges {
            expected_revision: None,
            cwd: root.clone(),
            repository: root.clone(),
            scope: DiscardScope::Unstaged,
        })
        .unwrap();
        assert_eq!(
            fs::read_to_string(root.join("src/lib.rs")).unwrap(),
            "staged\n"
        );
        assert!(!root.join("stray.txt").exists());
        assert_eq!(
            fs::read_to_string(child.join("child.txt")).unwrap(),
            "keep child\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("ignored.txt")).unwrap(),
            "keep ignored\n"
        );

        // Full discard reverts staged + unstaged + untracked while keeping child & ignored.
        fs::write(root.join("another.txt"), "remove too\n").unwrap();
        execute(WorkspaceOperation::DiscardRepositoryChanges {
            expected_revision: None,
            cwd: root.clone(),
            repository: root.clone(),
            scope: DiscardScope::All,
        })
        .unwrap();
        assert_eq!(
            fs::read_to_string(root.join("src/lib.rs")).unwrap(),
            original
        );
        assert!(!root.join("another.txt").exists());
        assert!(
            collect(&root, ReviewDiffSource::Uncommitted)
                .numstat
                .is_empty()
        );
        assert_eq!(
            fs::read_to_string(child.join("child.txt")).unwrap(),
            "keep child\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("ignored.txt")).unwrap(),
            "keep ignored\n"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn discard_repository_changes_works_on_unborn_repositories() {
        let root = std::env::temp_dir().join(format!("launcher-unborn-discard-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        crate::test_git::init_repo(&root, "main");
        fs::write(root.join("staged.txt"), "staged\n").unwrap();
        git_ok(&root, &["add", "staged.txt"]);
        fs::write(root.join("untracked.txt"), "untracked\n").unwrap();

        execute(WorkspaceOperation::DiscardRepositoryChanges {
            expected_revision: None,
            cwd: root.clone(),
            repository: root.clone(),
            scope: DiscardScope::Unstaged,
        })
        .unwrap();
        assert!(root.join("staged.txt").exists());
        assert!(!root.join("untracked.txt").exists());

        execute(WorkspaceOperation::DiscardRepositoryChanges {
            expected_revision: None,
            cwd: root.clone(),
            repository: root.clone(),
            scope: DiscardScope::All,
        })
        .unwrap();
        assert!(!root.join("staged.txt").exists());
        assert!(
            collect(&root, ReviewDiffSource::Uncommitted)
                .numstat
                .is_empty()
        );
        fs::remove_dir_all(root).unwrap();
    }
}
