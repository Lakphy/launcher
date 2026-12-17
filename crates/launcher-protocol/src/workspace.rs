use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

use crate::composer::{FileEntry, SlashCommand};
use crate::git::{AgentInvocation, BranchSnapshot, CommitSnapshot, CreatedWorktree, Repository};
use crate::model::{Checkpoint, ProviderKind};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub enum ReviewDiffSource {
    LastTurn {
        session_id: Uuid,
        turn_id: Uuid,
        turn_count: usize,
    },
    Uncommitted,
    Unstaged,
    Staged,
    Committed,
    Branch,
}

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ReviewDiffData {
    pub source: ReviewDiffSource,
    pub numstat: String,
    pub patch: String,
    pub complete_context: bool,
    /// In the combined uncommitted view a partially staged path appears
    /// in both lists. Names are literal paths relative to the checkout.
    #[serde(default)]
    pub staged_paths: Vec<String>,
    #[serde(default)]
    pub unstaged_paths: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct WorkingTreeEntry {
    pub relative_path: String,
    #[ts(type = "string")]
    pub absolute_path: PathBuf,
    pub name: String,
    pub is_dir: bool,
    pub expanded: bool,
    pub depth: usize,
}

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[serde(tag = "type", rename_all = "camelCase")]
#[derive(strum_macros::IntoStaticStr)]
pub enum WorkspaceOperation {
    /// Retrieve the outcome of a previous write on this daemon, or join
    /// it if still running. This query can never start or repeat the write.
    AwaitMutation {
        request_id: Uuid,
    },
    ListTree {
        #[ts(type = "string")]
        root: PathBuf,
        #[ts(type = "string[]")]
        expanded_paths: Vec<PathBuf>,
    },
    BrowseDirectory {
        #[ts(type = "string | null")]
        path: Option<PathBuf>,
    },
    ReadTextFile {
        #[ts(type = "string")]
        root: PathBuf,
        #[ts(type = "string")]
        relative_path: PathBuf,
    },
    WriteTextFile {
        #[ts(type = "string")]
        root: PathBuf,
        #[ts(type = "string")]
        relative_path: PathBuf,
        content: String,
        /// Opaque token returned by ReadTextFile or the last successful save.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        expected_version: Option<String>,
    },
    ListProjectFiles {
        #[ts(type = "string")]
        root: PathBuf,
        cap: usize,
    },
    DiscoverSlashCommands {
        provider: ProviderKind,
        #[ts(type = "string")]
        project_root: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        binary_override: Option<String>,
    },
    CreateProjectlessWorkspace {
        prompt: Option<String>,
    },
    MigrateProjectlessWorkspace {
        #[ts(type = "string")]
        path: PathBuf,
    },
    InspectBranches {
        #[ts(type = "string")]
        cwd: PathBuf,
        /// Return the current branch and status of every working tree instead
        /// of the branch picker snapshot. Older daemons ignore this option.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        recursive: Option<bool>,
    },
    CheckoutBranch {
        #[ts(type = "string")]
        cwd: PathBuf,
        /// Pin the checkout selected by the branch picker. Older clients
        /// only supplied the workspace, which may be a subdirectory.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        repository: Option<PathBuf>,
        branch: String,
        create: bool,
    },
    CreateWorktree {
        #[ts(type = "string")]
        project_path: PathBuf,
        project_id: Uuid,
        session_id: Uuid,
        prompt: String,
        base_branch: Option<String>,
    },
    InspectCommit {
        #[ts(type = "string")]
        cwd: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        repository: Option<PathBuf>,
    },
    GenerateCommitMessage {
        #[ts(type = "string")]
        cwd: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        repository: Option<PathBuf>,
        include_unstaged: bool,
        invocation: AgentInvocation,
    },
    Commit {
        #[ts(type = "string")]
        cwd: PathBuf,
        message: String,
        include_unstaged: bool,
        push: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        expected_revision: Option<String>,
    },
    Push {
        #[ts(type = "string")]
        cwd: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        expected_revision: Option<String>,
    },
    // Review writes require an explicit checkout. A daemon predating these
    // operations must reject them rather than silently targeting the parent.
    SetReviewFileStaged {
        #[ts(type = "string")]
        cwd: PathBuf,
        #[ts(type = "string")]
        repository: PathBuf,
        #[ts(type = "string")]
        relative_path: PathBuf,
        staged: bool,
    },
    ReviewCommit {
        #[ts(type = "string")]
        cwd: PathBuf,
        #[ts(type = "string")]
        repository: PathBuf,
        message: String,
        push: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        expected_revision: Option<String>,
    },
    ReviewPush {
        #[ts(type = "string")]
        cwd: PathBuf,
        #[ts(type = "string")]
        repository: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        expected_revision: Option<String>,
    },
    Fetch {
        #[ts(type = "string")]
        cwd: PathBuf,
    },
    Pull {
        #[ts(type = "string")]
        cwd: PathBuf,
    },
    CaptureTurnStart {
        #[ts(type = "string")]
        cwd: PathBuf,
        session_id: Uuid,
        turn_count: usize,
        /// Request Bool indicating whether a rollback point was created.
        /// Older daemons ignore this flag and only return Ack.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        report_available: Option<bool>,
    },
    CaptureTurn {
        #[ts(type = "string")]
        cwd: PathBuf,
        session_id: Uuid,
        turn_count: usize,
    },
    /// Wait for a pending capture, then return its stored checkpoint or Ack.
    /// Never run Git or acknowledge queue entries. Requires readCheckpoint.
    ReadCheckpoint {
        session_id: Uuid,
        turn_id: Uuid,
    },
    CaptureRef {
        #[ts(type = "string")]
        cwd: PathBuf,
        git_ref: String,
    },
    RestoreRef {
        #[ts(type = "string")]
        cwd: PathBuf,
        git_ref: String,
    },
    HasRef {
        #[ts(type = "string")]
        cwd: PathBuf,
        git_ref: String,
    },
    SessionTurnRefs {
        #[ts(type = "string")]
        cwd: PathBuf,
        session_id: Uuid,
    },
    DeleteRef {
        #[ts(type = "string")]
        cwd: PathBuf,
        git_ref: String,
    },
    DeleteTurnRefsAfter {
        #[ts(type = "string")]
        cwd: PathBuf,
        session_id: Uuid,
        retained_turn_count: usize,
        previous_turn_count: usize,
    },
    DeleteSessionRefs {
        #[ts(type = "string")]
        cwd: PathBuf,
        session_id: Uuid,
    },
    CopySessionRefs {
        #[ts(type = "string")]
        cwd: PathBuf,
        source_session_id: Uuid,
        target_session_id: Uuid,
        through_turn_count: usize,
    },
    CollectReviewDiff {
        #[ts(type = "string")]
        cwd: PathBuf,
        /// A discovered checkout to review in full. Omit for workspace-relative
        /// diffs, including turn checkpoints.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        repository: Option<PathBuf>,
        source: ReviewDiffSource,
    },
}

impl WorkspaceOperation {
    /// User-visible writes can outlive the connection that submitted them.
    /// Internal turn checkpoints retain their own recovery protocol.
    pub fn is_mutation(&self) -> bool {
        matches!(
            self,
            Self::CheckoutBranch { .. }
                | Self::WriteTextFile { .. }
                | Self::Commit { .. }
                | Self::Push { .. }
                | Self::SetReviewFileStaged { .. }
                | Self::ReviewCommit { .. }
                | Self::ReviewPush { .. }
                | Self::Fetch { .. }
                | Self::Pull { .. }
                | Self::RestoreRef { .. }
                | Self::CreateWorktree { .. }
        )
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum WorkspaceResult {
    Ack,
    WorkingTree {
        entries: Vec<WorkingTreeEntry>,
    },
    Directory {
        #[ts(type = "string")]
        path: PathBuf,
        #[ts(type = "string | null")]
        parent: Option<PathBuf>,
        #[ts(type = "string")]
        home: PathBuf,
        #[ts(type = "string")]
        filesystem_root: PathBuf,
        entries: Vec<WorkingTreeEntry>,
    },
    TextFile {
        content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        version: Option<String>,
    },
    TextFileWritten {
        version: String,
    },
    ProjectFiles {
        entries: Vec<FileEntry>,
    },
    SlashCommands {
        commands: Vec<SlashCommand>,
    },
    ProjectlessWorkspace {
        #[ts(type = "string")]
        cwd: PathBuf,
    },
    Branches {
        snapshot: Option<BranchSnapshot>,
    },
    Repositories {
        entries: Vec<Repository>,
        incomplete: bool,
    },
    BranchChanged {
        snapshot: BranchSnapshot,
    },
    WorktreeCreated {
        worktree: CreatedWorktree,
    },
    CommitSnapshot {
        snapshot: CommitSnapshot,
    },
    CommitMessage {
        message: String,
    },
    Checkpoint {
        checkpoint: Checkpoint,
    },
    Bool {
        value: bool,
    },
    TurnRefs {
        turn_counts: Vec<usize>,
    },
    ReviewDiff {
        data: ReviewDiffData,
    },
}
