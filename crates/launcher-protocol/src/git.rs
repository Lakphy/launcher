use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::model::ProviderKind;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, TS)]
pub struct BranchEntry {
    pub name: String,
    pub checked_out_elsewhere: bool,
    /// Six-character abbreviated commit hash at the branch tip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub commit_id: Option<String>,
    /// Unix timestamp (seconds) when the branch tip commit was last updated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub updated_at: Option<i64>,
    /// Author name of the branch tip commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub author: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, TS)]
pub struct BranchSnapshot {
    #[ts(type = "string")]
    pub repository: PathBuf,
    pub current: Option<String>,
    pub detached_head: Option<String>,
    pub default_branch: Option<String>,
    pub branches: Vec<BranchEntry>,
    pub additions: u64,
    pub deletions: u64,
}

impl BranchSnapshot {
    pub fn display_branch(&self) -> Option<&str> {
        self.current.as_deref().or(self.detached_head.as_deref())
    }
}

/// A single working tree. A failure in a nested repository must not hide
/// its siblings or turn into a misleading clean status.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, TS)]
pub struct Repository {
    #[ts(type = "string")]
    pub root: PathBuf,
    pub status: Option<RepoStatus>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, TS)]
pub struct RepoStatus {
    pub branch: String,
    pub upstream: Option<String>,
    /// Local commits ahead of and behind the last known upstream, respectively.
    pub divergence: Option<(usize, usize)>,
    /// Distinct changed files, including untracked files. A partially staged
    /// file belongs to both sets below, but counts only once here.
    pub uncommitted: usize,
    pub unstaged: usize,
    pub staged: usize,
    /// Total added and deleted lines across all uncommitted changes (including
    /// untracked text files).
    #[serde(default)]
    pub uncommitted_additions: u64,
    #[serde(default)]
    pub uncommitted_deletions: u64,
    /// Added and deleted lines in unstaged working-tree changes (including
    /// untracked text files).
    #[serde(default)]
    pub unstaged_additions: u64,
    #[serde(default)]
    pub unstaged_deletions: u64,
    /// Added and deleted lines currently staged in the index.
    #[serde(default)]
    pub staged_additions: u64,
    #[serde(default)]
    pub staged_deletions: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize, TS)]
pub struct CommitSnapshot {
    pub branch: String,
    pub additions: u64,
    pub deletions: u64,
    pub staged_additions: u64,
    pub staged_deletions: u64,
    pub has_staged: bool,
    pub has_unstaged: bool,
    pub can_push: bool,
    /// Review confirmation shows only the remote name and branch, never its URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub push_destination: Option<String>,
    /// Opaque identity of the checkout, HEAD, index, and push destination.
    /// Keep absent when talking to a daemon that predates guarded Git writes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub revision: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
pub struct AgentInvocation {
    pub provider: ProviderKind,
    #[ts(type = "string")]
    pub binary: PathBuf,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, TS)]
pub struct CreatedWorktree {
    #[ts(type = "string")]
    pub path: PathBuf,
    pub branch: String,
}
