use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

use crate::composer::{FileEntry, SlashCommand};
use crate::git::{AgentInvocation, BranchSnapshot, CommitSnapshot, CreatedWorktree, Repository};
use crate::model::ProviderKind;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub enum ReviewDiffSource {
    #[default]
    Uncommitted,
    Unstaged,
    Staged,
    Committed,
    Branch,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub enum DiscardScope {
    /// Revert both staged and unstaged changes back to HEAD (deleting untracked/new files).
    #[default]
    All,
    /// Revert only unstaged working-tree changes back to the index (deleting untracked files).
    Unstaged,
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

/// Applied by the host to the entire listing before the first page is served.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub enum PickerSort {
    Name,
    Modified,
    Created,
    Size,
    Kind,
}

/// Metadata is specific to the open/save dialog. The workspace tree and
/// legacy directory browser don't need the extra file stats or wire traffic.
#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct PickerEntry {
    pub name: String,
    pub absolute_path: PathBuf,
    pub is_dir: bool,
    pub is_symlink: bool,
    /// Bytes for files, absent for directories.
    pub size: Option<u64>,
    /// Unix seconds. Some filesystems do not expose a creation time.
    pub modified: Option<i64>,
    pub created: Option<i64>,
    /// Lowercase extension, empty for folders and extensionless files.
    pub kind: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct PickerPlace {
    pub key: String,
    pub path: PathBuf,
}

pub const PICKER_THUMBNAIL_BATCH: usize = 8;
pub const PICKER_THUMBNAIL_EDGE: u32 = 112;
pub const PICKER_THUMBNAIL_FILE_LIMIT: u64 = 8 * 1024 * 1024;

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
    HostContext,
    OpenPreview {
        url: String,
    },
    ClosePreview {
        preview_id: Uuid,
    },
    VerifyLocalHost {
        challenge: Uuid,
    },
    EnsureProject {
        path: PathBuf,
    },
    BrowseDirectoryPage {
        path: Option<PathBuf>,
        query: String,
        hidden: bool,
        directories_only: bool,
        cursor: Option<String>,
        limit: usize,
    },
    /// Requires hostFilePicker. When set, scope confines browsing to a
    /// workspace and supplies a host-relative directory for Save As.
    BrowsePicker {
        path: Option<PathBuf>,
        query: String,
        hidden: bool,
        cursor: Option<String>,
        limit: usize,
        sort: PickerSort,
        descending: bool,
        scope: Option<PathBuf>,
    },
    /// Optional, host-specific metadata for one selected item.
    InspectPickerItem {
        parent: PathBuf,
        name: String,
        scope: Option<PathBuf>,
    },
    /// Only the visible icon grid or filmstrip, in display order.
    PickerThumbnails {
        parent: PathBuf,
        names: Vec<String>,
        scope: Option<PathBuf>,
    },
    CreatePickerFolder {
        parent: PathBuf,
        name: String,
        scope: Option<PathBuf>,
    },
    /// Both source and relative_path are relative to root. Unlike a legacy
    /// SaveAs, this operation cannot replace the source through an alias.
    SavePickerCopy {
        root: PathBuf,
        relative_path: PathBuf,
        source: PathBuf,
        content: String,
        expected_version: Option<String>,
    },
    ResolveResource {
        root: PathBuf,
        base: Option<PathBuf>,
        path: PathBuf,
        image: bool,
    },
    ReadEditorDraft {
        root: PathBuf,
        relative_path: PathBuf,
    },
    PutEditorDraft {
        root: PathBuf,
        relative_path: PathBuf,
        expected_revision: Option<Uuid>,
        base_version: String,
        content: Option<String>,
    },
    SaveAs {
        root: PathBuf,
        relative_path: PathBuf,
        content: String,
        expected_version: Option<String>,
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
    PrepareDiscard {
        cwd: PathBuf,
        repository: PathBuf,
        relative_path: Option<PathBuf>,
        scope: DiscardScope,
    },
    DiscardReviewFile {
        #[ts(type = "string")]
        cwd: PathBuf,
        #[ts(type = "string")]
        repository: PathBuf,
        #[ts(type = "string")]
        relative_path: PathBuf,
        #[serde(default)]
        scope: DiscardScope,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        expected_revision: Option<String>,
    },
    DiscardRepositoryChanges {
        #[ts(type = "string")]
        cwd: PathBuf,
        #[ts(type = "string")]
        repository: PathBuf,
        #[serde(default)]
        scope: DiscardScope,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        expected_revision: Option<String>,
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
    CollectReviewDiff {
        #[ts(type = "string")]
        cwd: PathBuf,
        /// A discovered checkout to review in full. Omit for workspace-relative
        /// diffs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        repository: Option<PathBuf>,
        source: ReviewDiffSource,
    },
}

impl WorkspaceOperation {
    /// User-visible writes can outlive the connection that submitted them.
    pub fn is_mutation(&self) -> bool {
        matches!(
            self,
            Self::CheckoutBranch { .. }
                | Self::WriteTextFile { .. }
                | Self::EnsureProject { .. }
                | Self::CreatePickerFolder { .. }
                | Self::SavePickerCopy { .. }
                | Self::SaveAs { .. }
                | Self::PutEditorDraft { .. }
                | Self::Commit { .. }
                | Self::Push { .. }
                | Self::SetReviewFileStaged { .. }
                | Self::DiscardReviewFile { .. }
                | Self::DiscardRepositoryChanges { .. }
                | Self::ReviewCommit { .. }
                | Self::ReviewPush { .. }
                | Self::Fetch { .. }
                | Self::Pull { .. }
                | Self::CreateWorktree { .. }
        )
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum WorkspaceResult {
    Ack,
    /// The commit exists locally. Never submit the same commit a second time.
    CommitPushFailed {
        target_changed: bool,
    },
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
    HostContext {
        os: String,
        home: Option<PathBuf>,
        roots: Vec<PathBuf>,
        projectless_root: Option<PathBuf>,
        separator: String,
        terminal: bool,
    },
    LocalHostProof {
        proof: Uuid,
    },
    ServicePreview {
        preview_id: Uuid,
        url: String,
        expires_in: u32,
    },
    Project {
        project: crate::model::Project,
    },
    DirectoryPage {
        path: PathBuf,
        parent: Option<PathBuf>,
        home: PathBuf,
        filesystem_root: PathBuf,
        entries: Vec<WorkingTreeEntry>,
        next_cursor: Option<String>,
    },
    PickerPage {
        path: PathBuf,
        parent: Option<PathBuf>,
        home: PathBuf,
        filesystem_root: PathBuf,
        entries: Vec<PickerEntry>,
        next_cursor: Option<String>,
        total: usize,
        /// Ordered from the first accessible ancestor to the current directory.
        ancestors: Vec<PathBuf>,
        places: Vec<PickerPlace>,
        relative: Option<PathBuf>,
        separator: String,
    },
    PickerFolder {
        path: PathBuf,
    },
    /// One base64 BGRA8 square per requested name, or null if unavailable.
    PickerThumbnails {
        images: Vec<Option<String>>,
    },
    PickerInfo {
        tags: Vec<String>,
        localized_kind: Option<String>,
        allocated_size: Option<u64>,
        /// Host-reported last use, in Unix seconds.
        last_opened: Option<i64>,
    },
    Resource {
        path: PathBuf,
        relative_path: PathBuf,
        is_dir: bool,
        image_data_url: Option<String>,
    },
    EditorDraft {
        revision: Option<Uuid>,
        base_version: Option<String>,
        content: Option<String>,
    },
    DiscardPlan {
        revision: String,
        paths: Vec<String>,
    },
    FileExists {
        version: String,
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
    ReviewDiff {
        data: ReviewDiffData,
    },
}
