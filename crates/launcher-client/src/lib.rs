//! Rust transport and lifecycle support for clients of `launcher-daemon`.
//!
//! This crate intentionally depends only on [`launcher_protocol`], so GUI and CLI
//! clients cannot accidentally reach daemon-owned filesystem, Git, database,
//! or provider implementations.

mod client;
pub mod command_env;
pub mod composer_complete;
pub mod computer_use;
pub mod driver;
pub mod management;
pub mod persistence;
mod process;
pub mod profiles;
mod workspace_client;

pub use client::{DaemonClient, ProbeError, RuntimeSubscription, TerminalSubscription};
pub use launcher_protocol::*;
pub use process::{
    ChildDrain, ChildShutdown, DEFAULT_EXPOSED_DAEMON_PORT, DaemonExposureSettings, DaemonProcess,
    DaemonSupervisor, parse_allowed_origins,
};
pub use workspace_client::{EditorDraft, WorkspaceClient};

pub mod git_branch {
    pub use launcher_protocol::git::{BranchEntry, BranchSnapshot};
}

pub mod git_commit {
    pub use launcher_protocol::git::AgentInvocation;
    pub use launcher_protocol::git::CommitSnapshot as Snapshot;
}

pub mod worktree {
    pub use launcher_protocol::git::CreatedWorktree;
}
