//! Daemon-owned Git checkpoint capture and restoration.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::model::{Checkpoint, CheckpointFile, CheckpointStatus, unix_time};

const TURN_START_METADATA_PREFIX: &str = "Launcher-Turn-Start: ";
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

// Share one deadline across the entire snapshot, including helpers spawned
// by filters and hooks. A simple revision lookup has a much smaller budget.
#[derive(Clone, Copy)]
struct Repository<'a> {
    cwd: &'a Path,
    deadline: Instant,
}

impl<'a> Repository<'a> {
    fn new(cwd: &'a Path) -> Self {
        Self {
            cwd,
            deadline: Instant::now() + Duration::from_secs(90),
        }
    }

    fn probe(&self, args: &[&str]) -> anyhow::Result<Output> {
        crate::repo_status::capture(
            crate::repo_sync::plain_git()
                .current_dir(self.cwd)
                .args(args),
            self.deadline.min(Instant::now() + Duration::from_secs(5)),
            None,
        )
    }
}

#[derive(Debug, Deserialize, Serialize)]
struct TurnStartMetadata {
    head: Option<String>,
    branch: Option<String>,
    refs: BTreeMap<String, String>,
}

pub(crate) struct CaptureTimer {
    session: Uuid,
    turn_count: usize,
    started: Instant,
}

impl CaptureTimer {
    pub(crate) fn new(session: Uuid, turn_count: usize) -> Self {
        Self {
            session,
            turn_count,
            started: Instant::now(),
        }
    }

    pub(crate) fn stage(&mut self, operation: &'static str, count: Option<usize>) {
        let now = Instant::now();
        let elapsed = now.duration_since(self.started);
        self.started = now;
        if elapsed.as_millis() >= 100 {
            let mut event = launcher_diagnostics::Event::new("checkpoint.slow_stage");
            event.session = Some(self.session);
            event.turn_count = Some(self.turn_count);
            event.operation = Some(operation);
            event.elapsed_ms = Some(elapsed.as_millis() as u64);
            event.count = count;
            event.emit();
        }
    }
}

pub fn checkpoint_ref(session_id: Uuid, turn_count: usize) -> String {
    format!("refs/launcher/session-{session_id}-turn-{turn_count}")
}

pub fn turn_start_ref(session_id: Uuid, turn_count: usize) -> String {
    format!("refs/launcher/session-{session_id}-turn-start-{turn_count}")
}

pub fn turn_diff_base_ref(session_id: Uuid, turn_count: usize) -> String {
    format!("refs/launcher/session-{session_id}-turn-diff-{turn_count}")
}

/// Capture the exact workspace state accepted for a turn before its provider
/// starts. This is intentionally distinct from the preceding turn's ending
/// checkpoint: a branch switch or terminal edit between turns must not be
/// attributed to either response. Returns false when no Git working tree
/// is available, so the client can warn before dispatching the prompt.
pub fn capture_turn_start(cwd: &Path, session_id: Uuid, turn_count: usize) -> anyhow::Result<bool> {
    let repo = Repository::new(cwd);
    let mut timer = CaptureTimer::new(session_id, turn_count);
    let available = is_git_repository(repo);
    timer.stage("repository_probe", None);
    if !available? {
        return Ok(false);
    }

    let head = resolve_ref(repo, "HEAD")?;
    let branch = symbolic_head(repo)?;
    let refs = repository_refs(repo)?;
    let metadata = TurnStartMetadata {
        head: head.clone(),
        branch,
        refs,
    };
    let message = format!(
        "Launcher turn start snapshot\n\n{TURN_START_METADATA_PREFIX}{}",
        serde_json::to_string(&metadata)?
    );
    let mut parents = Vec::new();
    let mut seen = HashSet::new();
    if let Some(head) = head.as_ref()
        && seen.insert(head.clone())
    {
        parents.push(head.clone());
    }
    for commit in metadata.refs.values() {
        if seen.insert(commit.clone()) {
            parents.push(commit.clone());
        }
    }
    timer.stage("start_refs", Some(metadata.refs.len()));
    let (commit, _) =
        capture_worktree_commit_from(repo, head.as_deref(), &message, &parents, Some(&mut timer))?;
    timer.stage("start_snapshot", None);
    let start_ref = turn_start_ref(session_id, turn_count);
    let baseline_ref = checkpoint_ref(session_id, turn_count.saturating_sub(1));
    let mut commands = format!("update {start_ref} {commit}\n");
    if resolve_ref(repo, &baseline_ref)?.is_none() {
        commands.push_str(&format!("create {baseline_ref} {commit}\n"));
    }
    let result = update_refs(repo, commands);
    timer.stage("start_publish", None);
    result.map(|()| true)
}

pub fn capture_turn(cwd: &Path, session_id: Uuid, turn_count: usize) -> anyhow::Result<Checkpoint> {
    let repo = Repository::new(cwd);
    let git_ref = checkpoint_ref(session_id, turn_count);
    let mut timer = CaptureTimer::new(session_id, turn_count);
    let available = is_git_repository(repo);
    timer.stage("repository_probe", None);
    if !available? {
        return Ok(Checkpoint {
            turn_count,
            git_ref,
            status: CheckpointStatus::Unavailable,
            files: Vec::new(),
            additions: 0,
            deletions: 0,
            created_at: unix_time(),
        });
    }

    let end_branch = symbolic_head(repo)?;
    let end_head = resolve_ref(repo, "HEAD")?;
    let (end_commit, end_tree) = capture_worktree_commit_from(
        repo,
        end_head.as_deref(),
        "Launcher worktree snapshot",
        &[],
        Some(&mut timer),
    )?;
    timer.stage("end_snapshot", None);

    // Compare immutable objects before publishing either ref. A failed diff
    // must leave the previously published snapshot and review base together.
    let mut commands = format!("update {git_ref} {end_commit}\n");
    let base = if turn_count == 0 {
        None
    } else if let Some(start) = resolve_ref(repo, &turn_start_ref(session_id, turn_count))? {
        let (commit, same_tree) = prepare_turn_diff_base(
            repo,
            &start,
            end_head.as_deref(),
            end_branch.as_deref(),
            &end_tree,
        )?;
        let diff_ref = turn_diff_base_ref(session_id, turn_count);
        commands.push_str(&format!("update {diff_ref} {commit}\n"));
        (!same_tree).then_some(commit)
    } else {
        resolve_ref(repo, &checkpoint_ref(session_id, turn_count - 1))?
    };
    timer.stage("diff_base", None);
    let files = match base {
        Some(base) => diff_files(repo, &base, &end_commit)?,
        None => Vec::new(),
    };
    timer.stage("numstat", Some(files.len()));
    update_refs(repo, commands)?;
    timer.stage("end_publish", None);
    let additions = files.iter().map(|file| file.additions).sum();
    let deletions = files.iter().map(|file| file.deletions).sum();
    Ok(Checkpoint {
        turn_count,
        git_ref,
        status: CheckpointStatus::Ready,
        files,
        additions,
        deletions,
        created_at: unix_time(),
    })
}

pub fn capture_ref(cwd: &Path, git_ref: &str) -> anyhow::Result<()> {
    let repo = Repository::new(cwd);
    let commit = worktree_commit(repo)?;
    git_output(repo, ["update-ref", git_ref, &commit])?;
    Ok(())
}

/// Capture the current worktree and untracked files as a dangling commit.
///
/// This shares the checkpoint path's isolated temporary index, so it never
/// stages or unstages the user's files. Review uses the returned treeish to
/// compare a stable worktree snapshot while edits continue on disk.
pub fn capture_worktree_commit(cwd: &Path) -> anyhow::Result<String> {
    worktree_commit(Repository::new(cwd))
}

fn worktree_commit(repo: Repository<'_>) -> anyhow::Result<String> {
    if !is_git_repository(repo)? {
        bail!("worktree snapshots require a Git repository");
    }
    let head = resolve_ref(repo, "HEAD")?;
    capture_worktree_commit_from(
        repo,
        head.as_deref(),
        "Launcher worktree snapshot",
        &[],
        None,
    )
    .map(|(commit, _)| commit)
}

fn capture_worktree_commit_from(
    repo: Repository<'_>,
    head: Option<&str>,
    message: &str,
    parents: &[String],
    mut timer: Option<&mut CaptureTimer>,
) -> anyhow::Result<(String, String)> {
    // Keep Git's stat cache for clean tracked files. Each worktree gets its
    // own seed. Renaming claims it exclusively without serializing concurrent
    // captures: a racing caller can always build a fresh private index.
    let git_dir = checked_output(repo.probe(&["rev-parse", "--absolute-git-dir"])?)?;
    let git_dir = Path::new(git_dir.trim_end_matches('\n'));
    if !git_dir.is_absolute() {
        bail!("git did not return an absolute worktree Git directory");
    }
    let seed = git_dir.join("launcher-checkpoint-index");
    let temporary_index = git_dir.join(format!("launcher-checkpoint-index-{}", Uuid::new_v4()));

    let result = (|| {
        if let Some(head) = head {
            // Always reset to this capture's HEAD without -u. In particular,
            // previously untracked files must pass today's ignore rules.
            let reused = fs::rename(&seed, &temporary_index).is_ok();
            if !reused
                || git_with_index(repo, &temporary_index, ["read-tree", "--reset", head]).is_err()
            {
                if reused {
                    fs::remove_file(&temporary_index)?;
                }
                git_with_index(repo, &temporary_index, ["read-tree", head])?;
            }
        }
        if let Some(timer) = timer.as_deref_mut() {
            timer.stage("prepare_index", None);
        }
        let add = git_with_index(
            repo,
            &temporary_index,
            ["add", "-A", "--", ".", crate::fs_ext::exclude_write_temps()],
        );
        if let Some(timer) = timer {
            timer.stage("add_worktree", None);
        }
        add?;
        let tree = git_with_index(repo, &temporary_index, ["write-tree"])?
            .trim()
            .to_owned();
        if tree.is_empty() {
            bail!("git write-tree returned no object id");
        }
        let mut arguments = vec![
            "commit-tree".to_owned(),
            tree.clone(),
            "-m".to_owned(),
            message.to_owned(),
        ];
        for parent in parents {
            arguments.push("-p".to_owned());
            arguments.push(parent.clone());
        }
        let commit = git_with_identity_and_index(repo, &temporary_index, &arguments)?
            .trim()
            .to_owned();
        if commit.is_empty() {
            bail!("git commit-tree returned no object id");
        }
        Ok((commit, tree))
    })();

    if result.is_err() || head.is_none() || fs::rename(&temporary_index, &seed).is_err() {
        let _ = fs::remove_file(&temporary_index);
    }
    let _ = fs::remove_file(temporary_index.with_extension("lock"));
    result
}

fn prepare_turn_diff_base(
    repo: Repository<'_>,
    start: &str,
    end_head: Option<&str>,
    end_branch: Option<&str>,
    end_tree: &str,
) -> anyhow::Result<(String, bool)> {
    // Read the raw commit once. Turn starts can have many parents, and
    // reading metadata must never invoke merge diff or signature machinery.
    let raw = git_output(repo, ["cat-file", "commit", start])?;
    let start_tree = raw
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("tree "));
    let encoded = raw
        .lines()
        .find_map(|line| line.strip_prefix(TURN_START_METADATA_PREFIX))
        .ok_or_else(|| anyhow!("turn starting checkpoint metadata is unavailable"))?;
    let metadata: TurnStartMetadata =
        serde_json::from_str(encoded).context("invalid turn starting checkpoint metadata")?;
    let same_line = match (metadata.branch.as_deref(), end_branch) {
        (Some(start), Some(end)) => start == end,
        (None, None) => metadata.head.as_deref() == end_head,
        _ => false,
    };

    if same_line {
        return Ok((start.to_owned(), start_tree == Some(end_tree)));
    }
    let target_base = target_branch_start(repo, start, &metadata, end_head, end_branch)?;
    let base = virtual_branch_start(repo, start, metadata.head.as_deref(), &target_base)?;
    Ok((base, false))
}

fn target_branch_start(
    repo: Repository<'_>,
    start_ref: &str,
    metadata: &TurnStartMetadata,
    end_head: Option<&str>,
    end_branch: Option<&str>,
) -> anyhow::Result<String> {
    if let Some(branch) = end_branch
        && let Some(commit) = metadata.refs.get(branch)
    {
        return Ok(commit.clone());
    }
    let Some(end_head) = end_head else {
        return empty_tree_commit(repo);
    };
    let new_commits = git_output(
        repo,
        [
            "rev-list",
            "--first-parent",
            "--reverse",
            end_head,
            "--not",
            start_ref,
        ],
    )?;
    let Some(first_new_commit) = new_commits.lines().find(|line| !line.trim().is_empty()) else {
        return Ok(end_head.to_owned());
    };
    resolve_ref(repo, &format!("{first_new_commit}^1"))?.map_or_else(|| empty_tree_commit(repo), Ok)
}

fn virtual_branch_start(
    repo: Repository<'_>,
    start_ref: &str,
    start_head: Option<&str>,
    target_base: &str,
) -> anyhow::Result<String> {
    let Some(start_head) = start_head else {
        return Ok(target_base.to_owned());
    };
    if start_head == target_base {
        return resolve_ref(repo, start_ref)?
            .ok_or_else(|| anyhow!("turn starting checkpoint `{start_ref}` is unavailable"));
    }
    let diff = crate::repo_status::capture(
        crate::repo_sync::plain_git()
            .args(["diff", "--quiet", "--no-ext-diff", start_head, start_ref])
            .current_dir(repo.cwd),
        repo.deadline,
        None,
    )?;
    match diff.status.code() {
        Some(0) => return Ok(target_base.to_owned()),
        Some(1) => {}
        _ => bail!("{}", command_error(&diff)),
    }

    // Recreate the state Git would have after carrying the user's pre-turn
    // dirty files onto the target branch. Comparing against the raw target tip
    // would otherwise attribute those already-present edits to the response.
    let output = git_output(
        repo,
        [
            "merge-tree",
            "--write-tree",
            "--merge-base",
            start_head,
            target_base,
            start_ref,
        ],
    )?;
    let tree = output
        .lines()
        .next()
        .map(str::trim)
        .filter(|tree| !tree.is_empty())
        .ok_or_else(|| anyhow!("git merge-tree returned no tree"))?;
    commit_tree(repo, tree, "Launcher turn diff base", &[])
}

fn empty_tree_commit(repo: Repository<'_>) -> anyhow::Result<String> {
    commit_tree(repo, EMPTY_TREE, "Launcher empty turn diff base", &[])
}

fn commit_tree(
    repo: Repository<'_>,
    tree: &str,
    message: &str,
    parents: &[String],
) -> anyhow::Result<String> {
    let common_dir = checked_output(repo.probe(&["rev-parse", "--git-common-dir"])?)?
        .trim()
        .to_owned();
    let common_dir = PathBuf::from(common_dir);
    let common_dir = if common_dir.is_absolute() {
        common_dir
    } else {
        repo.cwd.join(common_dir)
    };
    let temporary_index = common_dir.join(format!("launcher-checkpoint-index-{}", Uuid::new_v4()));
    let mut arguments = vec![
        "commit-tree".to_owned(),
        tree.to_owned(),
        "-m".to_owned(),
        message.to_owned(),
    ];
    for parent in parents {
        arguments.push("-p".to_owned());
        arguments.push(parent.clone());
    }
    git_with_identity_and_index(repo, &temporary_index, &arguments)
        .map(|commit| commit.trim().to_owned())
}

pub fn restore_ref(cwd: &Path, git_ref: &str) -> anyhow::Result<()> {
    let repo = Repository::new(cwd);
    let commit = resolve_ref(repo, git_ref)?
        .ok_or_else(|| anyhow!("checkpoint `{git_ref}` is unavailable"))?;
    git_output(
        repo,
        [
            "restore",
            "--source",
            &commit,
            "--worktree",
            "--staged",
            "--",
            ".",
        ],
    )?;
    git_output(repo, ["clean", "-qfd", "--", "."])?;
    if resolve_ref(repo, "HEAD")?.is_some() {
        git_output(repo, ["reset", "--quiet", "--", "."])?;
    }
    Ok(())
}

pub fn has_ref(cwd: &Path, git_ref: &str) -> bool {
    try_has_ref(cwd, git_ref).unwrap_or(false)
}

pub fn try_has_ref(cwd: &Path, git_ref: &str) -> anyhow::Result<bool> {
    Ok(!outside_worktree(cwd) && resolve_ref(Repository::new(cwd), git_ref)?.is_some())
}

/// Every turn count that has a checkpoint ref for `session_id`, resolved with
/// a single `git for-each-ref` instead of one `git rev-parse` per turn.
pub fn session_turn_refs(cwd: &Path, session_id: Uuid) -> HashSet<usize> {
    try_session_turn_refs(cwd, session_id).unwrap_or_default()
}

pub fn try_session_turn_refs(cwd: &Path, session_id: Uuid) -> anyhow::Result<HashSet<usize>> {
    Ok(
        session_checkpoint_ref_commits(Repository::new(cwd), session_id)?
            .turns
            .into_keys()
            .collect(),
    )
}

pub fn delete_ref(cwd: &Path, git_ref: &str) -> anyhow::Result<()> {
    git_output(Repository::new(cwd), ["update-ref", "-d", git_ref])
        .with_context(|| format!("failed to delete checkpoint `{git_ref}`"))?;
    Ok(())
}

pub fn delete_turn_refs_after(
    cwd: &Path,
    session_id: Uuid,
    retained_turn_count: usize,
    previous_turn_count: usize,
) -> anyhow::Result<()> {
    let repo = Repository::new(cwd);
    let mut commands = String::new();
    for turn_count in retained_turn_count + 1..=previous_turn_count {
        commands.push_str(&format!(
            "delete {}\ndelete {}\ndelete {}\n",
            checkpoint_ref(session_id, turn_count),
            turn_start_ref(session_id, turn_count),
            turn_diff_base_ref(session_id, turn_count)
        ));
    }
    update_refs(repo, commands)
}

pub fn delete_session_refs(
    cwd: &Path,
    session_id: Uuid,
    last_turn_count: usize,
) -> anyhow::Result<()> {
    let repo = Repository::new(cwd);
    let mut commands = String::new();
    for turn_count in 0..=last_turn_count {
        commands.push_str(&format!(
            "delete {}\n",
            checkpoint_ref(session_id, turn_count)
        ));
        if turn_count > 0 {
            commands.push_str(&format!(
                "delete {}\ndelete {}\n",
                turn_start_ref(session_id, turn_count),
                turn_diff_base_ref(session_id, turn_count)
            ));
        }
    }
    update_refs(repo, commands)
}

/// Delete every checkpoint ref owned by a session without requiring a client
/// to know how many turns are stored. This is the remote-safe deletion path:
/// the daemon enumerates its own repository refs as the authority.
pub fn delete_all_session_refs(cwd: &Path, session_id: Uuid) -> anyhow::Result<()> {
    let repo = Repository::new(cwd);
    let refs = session_checkpoint_ref_commits(repo, session_id)?;
    let mut commands = String::new();
    for turn_count in refs.turns.keys() {
        commands.push_str(&format!(
            "delete {}\n",
            checkpoint_ref(session_id, *turn_count)
        ));
    }
    for turn_count in refs.starts.keys() {
        commands.push_str(&format!(
            "delete {}\n",
            turn_start_ref(session_id, *turn_count)
        ));
    }
    for turn_count in refs.diff_bases.keys() {
        commands.push_str(&format!(
            "delete {}\n",
            turn_diff_base_ref(session_id, *turn_count)
        ));
    }
    update_refs(repo, commands)
}

pub fn copy_session_refs(
    cwd: &Path,
    source_session_id: Uuid,
    target_session_id: Uuid,
    through_turn_count: usize,
) -> anyhow::Result<()> {
    let repo = Repository::new(cwd);
    let source = session_checkpoint_ref_commits(repo, source_session_id)?;
    let mut commands = String::new();
    for turn_count in 0..=through_turn_count {
        if let Some(commit) = source.turns.get(&turn_count) {
            commands.push_str(&format!(
                "update {} {commit}\n",
                checkpoint_ref(target_session_id, turn_count)
            ));
        }
        if turn_count == 0 {
            continue;
        }
        if let Some(commit) = source.starts.get(&turn_count) {
            commands.push_str(&format!(
                "update {} {commit}\n",
                turn_start_ref(target_session_id, turn_count)
            ));
        }
        if let Some(commit) = source.diff_bases.get(&turn_count) {
            commands.push_str(&format!(
                "update {} {commit}\n",
                turn_diff_base_ref(target_session_id, turn_count)
            ));
        }
    }
    update_refs(repo, commands)
}

#[derive(Default)]
struct SessionCheckpointRefs {
    turns: HashMap<usize, String>,
    starts: HashMap<usize, String>,
    diff_bases: HashMap<usize, String>,
}

/// Every checkpoint ref for `session_id`, resolved in one `git for-each-ref`.
fn session_checkpoint_ref_commits(
    repo: Repository<'_>,
    session_id: Uuid,
) -> anyhow::Result<SessionCheckpointRefs> {
    if outside_worktree(repo.cwd) {
        return Ok(SessionCheckpointRefs::default());
    }
    let prefix = format!("refs/launcher/session-{session_id}-");
    checked_output(repo.probe(&[
        "for-each-ref",
        "--format=%(refname) %(objectname)",
        &format!("{prefix}*"),
    ])?)
    .map(|output| {
        let mut refs = SessionCheckpointRefs::default();
        for line in output.lines() {
            let Some((refname, commit)) = line.trim().split_once(' ') else {
                continue;
            };
            let Some(suffix) = refname.strip_prefix(prefix.as_str()) else {
                continue;
            };
            let target = if let Some(turn_count) = suffix.strip_prefix("turn-start-") {
                turn_count
                    .parse()
                    .ok()
                    .map(|turn_count| (&mut refs.starts, turn_count))
            } else if let Some(turn_count) = suffix.strip_prefix("turn-diff-") {
                turn_count
                    .parse()
                    .ok()
                    .map(|turn_count| (&mut refs.diff_bases, turn_count))
            } else if let Some(turn_count) = suffix.strip_prefix("turn-") {
                turn_count
                    .parse()
                    .ok()
                    .map(|turn_count| (&mut refs.turns, turn_count))
            } else {
                None
            };
            if let Some((target, turn_count)) = target {
                target.insert(turn_count, commit.to_owned());
            }
        }
        refs
    })
}

/// Applies a batch of ref updates through one `git update-ref --stdin`.
///
/// Deleting a fifty-turn session's checkpoints was fifty `git` invocations run
/// serially on the thread that had just been asked to remove the session. The
/// batch form is one process, and it is atomic: either the whole set applies or
/// none of it does. Deleting a ref that is already gone is not an error.
///
/// Checkpoint ref names are generated, never user text, so they cannot contain
/// the space or newline this line-oriented format delimits on.
fn update_refs(repo: Repository<'_>, commands: String) -> anyhow::Result<()> {
    if commands.is_empty() {
        return Ok(());
    }
    let output = crate::repo_status::capture(
        crate::repo_sync::plain_git()
            .args(["update-ref", "--stdin"])
            .current_dir(repo.cwd),
        repo.deadline,
        Some(commands.into_bytes()),
    )?;
    ensure!(output.status.success(), "{}", command_error(&output));
    Ok(())
}

fn diff_files(
    repo: Repository<'_>,
    from_ref: &str,
    to_ref: &str,
) -> anyhow::Result<Vec<CheckpointFile>> {
    let output = git_output(repo, ["diff", "--numstat", from_ref, to_ref, "--", "."])?;
    let mut files = Vec::new();
    for line in output.lines().filter(|line| !line.trim().is_empty()) {
        let mut columns = line.splitn(3, '\t');
        let additions = columns.next().unwrap_or("0").parse().unwrap_or(0);
        let deletions = columns.next().unwrap_or("0").parse().unwrap_or(0);
        let Some(path) = columns.next() else {
            continue;
        };
        files.push(CheckpointFile {
            path: path.to_owned(),
            additions,
            deletions,
        });
    }
    Ok(files)
}

fn outside_worktree(cwd: &Path) -> bool {
    // Git may be an expensive toolchain shim on macOS. Only skip discovery
    // when we can rule out a .git directory or gitfile along the physical path.
    fs::canonicalize(cwd).is_ok_and(|path| {
        path.ancestors().all(|parent| {
            parent
                .join(".git")
                .symlink_metadata()
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        })
    })
}

fn is_git_repository(repo: Repository<'_>) -> anyhow::Result<bool> {
    if outside_worktree(repo.cwd) {
        return Ok(false);
    }
    // A transient failure starting the toolchain must not strand an offline
    // queue. Only retry this first, read-only probe, never a mutation.
    let probe = || repo.probe(&["rev-parse", "--is-inside-work-tree"]);
    let output = match probe() {
        Ok(output) if output.status.success() => output,
        _ if Instant::now() < repo.deadline => probe()?,
        result => result?,
    };
    // In a bare repo or inside .git, rev-parse succeeds but prints false.
    ensure!(output.status.success(), "{}", command_error(&output));
    match output.stdout.trim_ascii() {
        b"true" => Ok(true),
        b"false" => Ok(false),
        _ => bail!("Git returned an invalid worktree status"),
    }
}

fn symbolic_head(repo: Repository<'_>) -> anyhow::Result<Option<String>> {
    optional_revision(repo.probe(&["symbolic-ref", "--quiet", "HEAD"])?)
}

fn repository_refs(repo: Repository<'_>) -> anyhow::Result<BTreeMap<String, String>> {
    let output = git_output(
        repo,
        [
            "for-each-ref",
            "--format=%(refname)%09%(objecttype)%09%(objectname)%09%(*objecttype)%09%(*objectname)",
            "refs/heads",
            "refs/remotes",
            "refs/tags",
        ],
    )?;
    Ok(output
        .lines()
        .filter_map(|line| {
            let mut fields = line.trim().split('\t');
            let refname = fields.next()?;
            let object_type = fields.next()?;
            let object = fields.next()?;
            let peeled_type = fields.next().unwrap_or_default();
            let peeled = fields.next().unwrap_or_default();
            let commit = if object_type == "commit" {
                object
            } else if peeled_type == "commit" {
                peeled
            } else {
                return None;
            };
            (!refname.is_empty() && !commit.is_empty())
                .then(|| (refname.to_owned(), commit.to_owned()))
        })
        .collect())
}

fn resolve_ref(repo: Repository<'_>, git_ref: &str) -> anyhow::Result<Option<String>> {
    let value = optional_revision(repo.probe(&[
        "rev-parse",
        "--verify",
        "--quiet",
        &format!("{git_ref}^{{commit}}"),
    ])?)?;
    if value.is_none() && git_ref.starts_with("refs/launcher/") {
        // Peeling to a commit also fails for a dangling object or a blob.
        // Neither permits a rewind to silently select an older checkpoint.
        let check = repo.probe(&["show-ref", "--exists", git_ref])?;
        let missing = match check.status.code() {
            Some(2) => true,
            Some(129) => {
                // Older Git lacks --exists. Reject even a warning about a
                // broken loose ref when checking its unpeeled object ID.
                let raw = repo.probe(&["rev-parse", "--verify", "--quiet", git_ref])?;
                raw.status.code() == Some(1) && raw.stderr.is_empty()
            }
            _ => false,
        };
        ensure!(missing, "Invalid or unreadable checkpoint `{git_ref}`");
    }
    Ok(value)
}

// Only --quiet's documented missing-ref or detached-HEAD result means
// absence. A timed-out probe must never cause an existing ref to be replaced.
fn optional_revision(output: Output) -> anyhow::Result<Option<String>> {
    if output.status.code() == Some(1) {
        return Ok(None);
    }
    ensure!(output.status.success(), "{}", command_error(&output));
    let value = String::from_utf8(output.stdout)?.trim().to_owned();
    ensure!(!value.is_empty(), "Git returned an empty revision");
    Ok(Some(value))
}

fn git_output<I, S>(repo: Repository<'_>, args: I) -> anyhow::Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let output = crate::repo_status::capture(
        crate::repo_sync::plain_git()
            .args(args)
            .current_dir(repo.cwd),
        repo.deadline,
        None,
    )?;
    checked_output(output)
}

fn git_with_index<I, S>(repo: Repository<'_>, index: &Path, args: I) -> anyhow::Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    git_with_environment(repo, index, args, false)
}

fn git_with_identity_and_index<I, S>(
    repo: Repository<'_>,
    index: &Path,
    args: I,
) -> anyhow::Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    git_with_environment(repo, index, args, true)
}

fn git_with_environment<I, S>(
    repo: Repository<'_>,
    index: &Path,
    args: I,
    identity: bool,
) -> anyhow::Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut command = crate::repo_sync::plain_git();
    command
        .args(["-c", "core.ignoreStat=false", "-c", "core.splitIndex=false"])
        .args(args)
        .current_dir(repo.cwd)
        .env("GIT_INDEX_FILE", index);
    if identity {
        command
            .env("GIT_AUTHOR_NAME", "Launcher")
            .env("GIT_AUTHOR_EMAIL", "launcher@localhost")
            .env("GIT_COMMITTER_NAME", "Launcher")
            .env("GIT_COMMITTER_EMAIL", "launcher@localhost");
    }
    let output = crate::repo_status::capture(&mut command, repo.deadline, None)?;
    checked_output(output)
}

fn checked_output(output: Output) -> anyhow::Result<String> {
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
    use super::*;

    fn git_ok(cwd: &Path, args: &[&str]) {
        let status = crate::command_env::plain_command("git")
            .args(args)
            .current_dir(cwd)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    fn git_text(cwd: &Path, args: &[&str]) -> String {
        let output = crate::command_env::plain_command("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?} failed");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    #[test]
    fn skips_git_only_when_no_worktree_marker_is_present() {
        let root = std::env::temp_dir().join(format!("launcher-probe-{}", Uuid::new_v4()));
        let nested = root.join("project/nested");
        fs::create_dir_all(&nested).unwrap();
        let expired = Repository {
            cwd: &nested,
            deadline: Instant::now(),
        };
        // TMPDIR can itself be in a checkout. In that case Git must be
        // consulted even before this test creates its own worktree.
        let temp_dir = root.parent().unwrap().canonicalize().unwrap();
        if temp_dir.ancestors().any(|p| p.join(".git").exists()) {
            assert!(is_git_repository(expired).is_err());
        } else {
            assert!(!is_git_repository(expired).unwrap());
        }
        assert!(!outside_worktree(&root.join("missing")));

        git_ok(
            &root,
            &["init", "--quiet", "--separate-git-dir=store", "project"],
        );
        assert!(root.join("project/.git").is_file());
        assert!(is_git_repository(Repository::new(&nested)).unwrap());
        #[cfg(unix)]
        {
            let alias = root.join("alias");
            std::os::unix::fs::symlink(&nested, &alias).unwrap();
            assert!(is_git_repository(Repository::new(&alias)).unwrap());
        }
        assert!(is_git_repository(expired).is_err());
        assert!(resolve_ref(expired, "HEAD").is_err());
        assert!(session_checkpoint_ref_commits(expired, Uuid::new_v4()).is_err());
        fs::write(root.join("project/.git"), "invalid gitfile\n").unwrap();
        assert!(is_git_repository(Repository::new(&nested)).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn invalid_checkpoint_objects_are_not_treated_as_missing() {
        let cwd = diverged_repository();
        let session = Uuid::new_v4();
        let start = turn_start_ref(session, 1);
        assert!(!try_has_ref(&cwd, &start).unwrap());
        let blob = git_text(&cwd, &["rev-parse", "HEAD:shared.txt"]);
        git_ok(&cwd, &["update-ref", &start, &blob]);
        assert!(try_has_ref(&cwd, &start).is_err());
        assert!(capture_turn(&cwd, session, 1).is_err());
        assert!(!try_has_ref(&cwd, &checkpoint_ref(session, 1)).unwrap());

        // Remove a real, private commit object, leaving the ref intact
        // regardless of whether Git uses loose refs or reftable.
        let commit = git_text(&cwd, &["commit-tree", "HEAD^{tree}", "-m", "checkpoint"]);
        git_ok(&cwd, &["update-ref", &start, &commit]);
        assert!(try_has_ref(&cwd, &start).unwrap());
        let (prefix, suffix) = commit.split_at(2);
        let objects = cwd.join(".git/objects");
        fs::rename(objects.join(prefix).join(suffix), objects.join("missing")).unwrap();
        assert!(try_has_ref(&cwd, &start).is_err());
        fs::remove_dir_all(cwd).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn stalled_add_releases_the_private_index_without_touching_the_users_index() {
        let cwd = diverged_repository();
        let tree = git_text(&cwd, &["write-tree"]);
        fs::write(cwd.join(".git/info/attributes"), "slow filter=stall\n").unwrap();
        git_ok(
            &cwd,
            &[
                "config",
                "filter.stall.clean",
                ": > .git/filter-started && sleep 12 && cat",
            ],
        );
        git_ok(&cwd, &["config", "filter.stall.required", "true"]);
        fs::write(cwd.join("slow"), "blocked").unwrap();
        let start = Instant::now();
        let error = worktree_commit(Repository {
            cwd: &cwd,
            deadline: start + Duration::from_secs(2),
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "git command timed out");
        assert!(
            cwd.join(".git/filter-started").exists(),
            "git add never reached the filter"
        );
        assert!(start.elapsed() < Duration::from_secs(8));
        assert!(!fs::read_dir(cwd.join(".git")).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("launcher-checkpoint-index")
        }));
        assert_eq!(git_text(&cwd, &["write-tree"]), tree);
        fs::remove_dir_all(cwd).unwrap();
    }

    fn diverged_repository() -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("launcher-checkpoints-{}", Uuid::new_v4()));
        fs::create_dir_all(&directory).unwrap();
        git_ok(&directory, &["init", "--quiet", "--initial-branch=main"]);
        git_ok(&directory, &["config", "user.name", "Launcher Test"]);
        git_ok(
            &directory,
            &["config", "user.email", "launcher@example.com"],
        );
        fs::write(directory.join("shared.txt"), "shared\n").unwrap();
        git_ok(&directory, &["add", "shared.txt"]);
        git_ok(&directory, &["commit", "--quiet", "-m", "baseline"]);

        git_ok(&directory, &["switch", "--quiet", "-c", "feature"]);
        fs::write(directory.join("feature-only.txt"), "feature\n").unwrap();
        fs::write(directory.join("target.txt"), "feature baseline\n").unwrap();
        git_ok(&directory, &["add", "feature-only.txt", "target.txt"]);
        git_ok(&directory, &["commit", "--quiet", "-m", "feature"]);

        git_ok(&directory, &["switch", "--quiet", "main"]);
        fs::write(directory.join("main-only.txt"), "main\n").unwrap();
        git_ok(&directory, &["add", "main-only.txt"]);
        git_ok(&directory, &["commit", "--quiet", "-m", "main"]);
        directory
    }

    #[test]
    fn concurrent_snapshots_claim_private_indexes_and_publish_one_seed() {
        let cwd = diverged_repository();
        let first = capture_worktree_commit(&cwd).unwrap();
        let expected = git_text(&cwd, &["rev-parse", &format!("{first}^{{tree}}")]);
        std::thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| {
                    let commit = capture_worktree_commit(&cwd).unwrap();
                    assert_eq!(
                        git_text(&cwd, &["rev-parse", &format!("{commit}^{{tree}}")]),
                        expected
                    );
                });
            }
        });
        let indexes = fs::read_dir(cwd.join(".git"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("launcher-checkpoint-index"))
            .collect::<Vec<_>>();
        assert_eq!(indexes, ["launcher-checkpoint-index"]);
        fs::remove_dir_all(cwd).unwrap();
    }

    #[test]
    fn warm_index_respects_edits_ignore_rules_and_user_staging() {
        let cwd = diverged_repository();
        fs::write(cwd.join("extra"), "untracked").unwrap();
        fs::write(cwd.join("main-only.txt"), "staged").unwrap();
        git_ok(&cwd, &["add", "main-only.txt"]);
        let staged = git_text(&cwd, &["write-tree"]);
        let first = capture_worktree_commit(&cwd).unwrap();
        assert_eq!(
            git_text(&cwd, &["show", &format!("{first}:extra")]),
            "untracked"
        );
        fs::write(cwd.join("shared.txt"), "edited\n").unwrap();
        fs::write(cwd.join(".gitignore"), "extra\n").unwrap();
        fs::remove_file(cwd.join("main-only.txt")).unwrap();
        let second = capture_worktree_commit(&cwd).unwrap();
        assert_eq!(
            git_text(&cwd, &["show", &format!("{second}:shared.txt")]),
            "edited"
        );
        assert_eq!(
            git_text(&cwd, &["ls-tree", "--name-only", &second]),
            ".gitignore\nshared.txt"
        );
        assert_eq!(git_text(&cwd, &["write-tree"]), staged);
        let seed = cwd.join(".git/launcher-checkpoint-index");
        assert!(seed.is_file());
        fs::write(&seed, "broken").unwrap();
        let third = capture_worktree_commit(&cwd).unwrap();
        assert_eq!(
            git_text(&cwd, &["rev-parse", &format!("{second}^{{tree}}")]),
            git_text(&cwd, &["rev-parse", &format!("{third}^{{tree}}")])
        );
        fs::remove_dir_all(cwd).unwrap();
    }

    #[test]
    fn session_turn_refs_lists_the_sessions_checkpoints_in_one_call() {
        let directory =
            std::env::temp_dir().join(format!("launcher-checkpoints-{}", Uuid::new_v4()));
        fs::create_dir_all(&directory).unwrap();
        git_ok(&directory, &["init", "--quiet"]);
        fs::write(directory.join("tracked.txt"), "baseline\n").unwrap();
        git_ok(&directory, &["add", "tracked.txt"]);
        git_ok(
            &directory,
            &[
                "-c",
                "user.name=Launcher Test",
                "-c",
                "user.email=launcher@example.com",
                "commit",
                "--quiet",
                "-m",
                "baseline",
            ],
        );

        let session = Uuid::new_v4();
        let other = Uuid::new_v4();
        capture_turn(&directory, session, 0).unwrap();
        capture_turn(&directory, session, 2).unwrap();
        capture_turn(&directory, other, 5).unwrap();

        assert_eq!(
            session_turn_refs(&directory, session),
            HashSet::from([0, 2])
        );
        assert_eq!(session_turn_refs(&directory, other), HashSet::from([5]));
        assert!(session_turn_refs(&directory, Uuid::new_v4()).is_empty());
        fs::remove_dir_all(&directory).ok();
    }

    /// Deletes and copies go through one batched `git update-ref --stdin`
    /// rather than a process per turn, so the semantics the loop used to give
    /// for free — gaps are skipped, an already-missing ref is not an error —
    /// are worth pinning down.
    #[test]
    fn refs_are_deleted_and_copied_in_batches() {
        let directory =
            std::env::temp_dir().join(format!("launcher-checkpoints-{}", Uuid::new_v4()));
        fs::create_dir_all(&directory).unwrap();
        git_ok(&directory, &["init", "--quiet"]);
        fs::write(directory.join("tracked.txt"), "baseline\n").unwrap();
        git_ok(&directory, &["add", "tracked.txt"]);
        git_ok(
            &directory,
            &[
                "-c",
                "user.name=Launcher Test",
                "-c",
                "user.email=launcher@example.com",
                "commit",
                "--quiet",
                "-m",
                "baseline",
            ],
        );

        let session = Uuid::new_v4();
        capture_turn(&directory, session, 0).unwrap();
        capture_turn_start(&directory, session, 1).unwrap();
        capture_turn(&directory, session, 1).unwrap();
        capture_turn(&directory, session, 3).unwrap();
        capture_ref(&directory, &turn_start_ref(session, 3)).unwrap();
        capture_ref(&directory, &turn_diff_base_ref(session, 3)).unwrap();

        // Turn 2 was never captured; the batch must tolerate the gap.
        let fork = Uuid::new_v4();
        copy_session_refs(&directory, session, fork, 3).unwrap();
        assert_eq!(
            session_turn_refs(&directory, fork),
            HashSet::from([0, 1, 3]),
            "a copy carries every ref the source actually has"
        );
        assert_eq!(
            resolve_ref(Repository::new(&directory), &checkpoint_ref(fork, 1)).unwrap(),
            resolve_ref(Repository::new(&directory), &checkpoint_ref(session, 1)).unwrap(),
            "and points at the same commit"
        );
        assert_eq!(
            resolve_ref(Repository::new(&directory), &turn_start_ref(fork, 1)).unwrap(),
            resolve_ref(Repository::new(&directory), &turn_start_ref(session, 1)).unwrap(),
            "the turn's distinct starting snapshot is copied too"
        );
        assert_eq!(
            resolve_ref(Repository::new(&directory), &turn_diff_base_ref(fork, 1)).unwrap(),
            resolve_ref(Repository::new(&directory), &turn_diff_base_ref(session, 1)).unwrap(),
            "the branch-aware review base is copied too"
        );

        delete_turn_refs_after(&directory, session, 1, 3).unwrap();
        assert_eq!(
            session_turn_refs(&directory, session),
            HashSet::from([0, 1]),
            "everything after the retained turn goes, missing ones included"
        );
        assert!(!has_ref(&directory, &turn_start_ref(session, 3)));
        assert!(!has_ref(&directory, &turn_diff_base_ref(session, 3)));

        delete_session_refs(&directory, fork, 3).unwrap();
        assert!(
            session_turn_refs(&directory, fork).is_empty(),
            "and a session's whole set goes in one call"
        );
        assert!(!has_ref(&directory, &turn_start_ref(fork, 1)));
        assert!(!has_ref(&directory, &turn_diff_base_ref(fork, 1)));

        // Nothing left to remove is a no-op, not a failure.
        delete_session_refs(&directory, fork, 3).unwrap();
        fs::remove_dir_all(&directory).ok();
    }

    #[test]
    fn captures_diffs_and_restores_tracked_and_untracked_files() {
        let directory =
            std::env::temp_dir().join(format!("launcher-checkpoints-{}", Uuid::new_v4()));
        fs::create_dir_all(&directory).unwrap();
        git_ok(&directory, &["init", "--quiet"]);
        git_ok(&directory, &["config", "core.autocrlf", "false"]);
        fs::write(directory.join("tracked.txt"), "baseline\n").unwrap();
        git_ok(&directory, &["add", "tracked.txt"]);
        git_ok(
            &directory,
            &[
                "-c",
                "user.name=Launcher Test",
                "-c",
                "user.email=launcher@example.com",
                "commit",
                "--quiet",
                "-m",
                "baseline",
            ],
        );

        let session_id = Uuid::new_v4();
        let baseline = capture_turn(&directory, session_id, 0).unwrap();
        assert_eq!(baseline.status, CheckpointStatus::Ready);

        fs::write(directory.join("tracked.txt"), "changed\n").unwrap();
        fs::write(directory.join("new.txt"), "new\n").unwrap();
        fs::write(directory.join("already-staged.txt"), "staged\n").unwrap();
        git_ok(&directory, &["add", "already-staged.txt"]);
        let turn = capture_turn(&directory, session_id, 1).unwrap();
        assert_eq!(turn.files.len(), 3);
        assert!(turn.totals_are_current());
        assert_eq!(
            turn.additions,
            turn.files.iter().map(|file| file.additions).sum::<u64>()
        );
        assert_eq!(
            turn.deletions,
            turn.files.iter().map(|file| file.deletions).sum::<u64>()
        );
        assert_eq!(
            git_text(&directory, &["diff", "--cached", "--name-only"]),
            "already-staged.txt"
        );

        let fork_session_id = Uuid::new_v4();
        copy_session_refs(&directory, session_id, fork_session_id, 1).unwrap();
        assert_eq!(
            resolve_ref(
                Repository::new(&directory),
                &checkpoint_ref(fork_session_id, 0)
            )
            .unwrap(),
            resolve_ref(Repository::new(&directory), &checkpoint_ref(session_id, 0)).unwrap()
        );
        assert_eq!(
            resolve_ref(
                Repository::new(&directory),
                &checkpoint_ref(fork_session_id, 1)
            )
            .unwrap(),
            resolve_ref(Repository::new(&directory), &checkpoint_ref(session_id, 1)).unwrap()
        );

        fs::write(directory.join("tracked.txt"), "later\n").unwrap();
        fs::remove_file(directory.join("new.txt")).unwrap();
        fs::write(directory.join("discard.txt"), "discard\n").unwrap();
        restore_ref(&directory, &turn.git_ref).unwrap();

        assert_eq!(
            fs::read_to_string(directory.join("tracked.txt")).unwrap(),
            "changed\n"
        );
        assert_eq!(
            fs::read_to_string(directory.join("new.txt")).unwrap(),
            "new\n"
        );
        assert!(!directory.join("discard.txt").exists());

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn switching_to_an_existing_branch_does_not_report_its_history_as_turn_changes() {
        let directory = diverged_repository();
        let session_id = Uuid::new_v4();
        capture_turn_start(&directory, session_id, 1).unwrap();

        git_ok(&directory, &["switch", "--quiet", "feature"]);
        let turn = capture_turn(&directory, session_id, 1).unwrap();

        assert!(
            turn.files.is_empty(),
            "a branch switch alone is not a file edit: {:?}",
            turn.files
        );
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn switching_between_preexisting_detached_commits_does_not_report_their_history() {
        let directory = diverged_repository();
        let older = git_text(&directory, &["rev-parse", "main^1"]);
        let newer = git_text(&directory, &["rev-parse", "main"]);
        git_ok(&directory, &["switch", "--quiet", "--detach", &older]);
        let session_id = Uuid::new_v4();
        capture_turn_start(&directory, session_id, 1).unwrap();

        git_ok(&directory, &["switch", "--quiet", "--detach", &newer]);
        let turn = capture_turn(&directory, session_id, 1).unwrap();

        assert!(
            turn.files.is_empty(),
            "a detached checkout alone is not a file edit: {:?}",
            turn.files
        );
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn branch_switch_reports_only_changes_made_on_the_target_branch() {
        let directory = diverged_repository();
        let session_id = Uuid::new_v4();
        capture_turn_start(&directory, session_id, 1).unwrap();

        git_ok(&directory, &["switch", "--quiet", "feature"]);
        fs::write(directory.join("target.txt"), "changed during turn\n").unwrap();
        git_ok(&directory, &["add", "target.txt"]);
        git_ok(&directory, &["commit", "--quiet", "-m", "turn change"]);
        fs::write(directory.join("untracked.txt"), "new during turn\n").unwrap();
        let turn = capture_turn(&directory, session_id, 1).unwrap();

        let paths = turn
            .files
            .iter()
            .map(|file| file.path.as_str())
            .collect::<HashSet<_>>();
        assert_eq!(paths, HashSet::from(["target.txt", "untracked.txt"]));
        assert!(!paths.contains("feature-only.txt"));
        assert!(!paths.contains("main-only.txt"));
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn a_branch_created_during_the_turn_uses_its_creation_point_as_the_diff_base() {
        let directory = diverged_repository();
        let session_id = Uuid::new_v4();
        capture_turn_start(&directory, session_id, 1).unwrap();

        git_ok(&directory, &["switch", "--quiet", "-c", "new-branch"]);
        fs::write(directory.join("shared.txt"), "changed on new branch\n").unwrap();
        git_ok(&directory, &["add", "shared.txt"]);
        git_ok(
            &directory,
            &["commit", "--quiet", "-m", "new branch change"],
        );
        let turn = capture_turn(&directory, session_id, 1).unwrap();

        assert_eq!(turn.files.len(), 1);
        assert_eq!(turn.files[0].path, "shared.txt");
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn dirty_files_carried_across_a_branch_switch_remain_part_of_the_starting_state() {
        let directory = diverged_repository();
        fs::write(directory.join("shared.txt"), "already dirty\n").unwrap();
        let session_id = Uuid::new_v4();
        capture_turn_start(&directory, session_id, 1).unwrap();

        git_ok(&directory, &["switch", "--quiet", "feature"]);
        let turn = capture_turn(&directory, session_id, 1).unwrap();

        assert!(
            turn.files.is_empty(),
            "pre-turn dirty state carried by Git is not a response edit: {:?}",
            turn.files
        );
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn unchanged_tree_still_publishes_both_restore_and_review_refs() {
        let directory = diverged_repository();
        let session = Uuid::new_v4();
        fs::write(directory.join("untracked.txt"), "pre-existing").unwrap();
        capture_turn_start(&directory, session, 1).unwrap();
        let end = capture_turn(&directory, session, 1).unwrap();
        assert!(end.files.is_empty());
        assert_eq!(
            resolve_ref(Repository::new(&directory), &turn_diff_base_ref(session, 1)).unwrap(),
            resolve_ref(Repository::new(&directory), &turn_start_ref(session, 1)).unwrap()
        );
        assert_eq!(
            git_text(
                &directory,
                &["show", &format!("{}:untracked.txt", end.git_ref)]
            ),
            "pre-existing"
        );
        assert!(git_text(&directory, &["diff", "--cached", "--name-only"]).is_empty());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn each_turn_uses_its_own_start_snapshot() {
        let directory = diverged_repository();
        let session_id = Uuid::new_v4();
        capture_turn_start(&directory, session_id, 1).unwrap();
        fs::write(directory.join("first-turn.txt"), "first\n").unwrap();
        let first = capture_turn(&directory, session_id, 1).unwrap();
        assert_eq!(first.files.len(), 1);

        fs::write(directory.join("between-turns.txt"), "external\n").unwrap();
        capture_turn_start(&directory, session_id, 2).unwrap();
        fs::write(directory.join("second-turn.txt"), "second\n").unwrap();
        let second = capture_turn(&directory, session_id, 2).unwrap();

        assert_eq!(second.files.len(), 1);
        assert_eq!(second.files[0].path, "second-turn.txt");
        fs::remove_dir_all(directory).ok();
    }
}
