//! Runtime target selection runs under the same task gate as prompt delivery.
//! Git and provider startup never hold the shared catalog lock.
use super::*;
use crate::model::SessionWorkspace;

/// Paths alone cannot distinguish the checkout the provider entered from
/// another directory later moved into its place. Do not use mtime here:
/// editing files must not invalidate the running task.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) struct WorkspaceIdentity {
    volume: u64,
    file: u128,
    created: Option<std::time::SystemTime>,
}

impl WorkspaceIdentity {
    pub(super) fn read(path: &std::path::Path) -> anyhow::Result<Self> {
        #[cfg(unix)]
        let (volume, file, metadata) = {
            use std::os::unix::fs::MetadataExt;
            let meta = path.metadata().context("task workspace is unavailable")?;
            (meta.dev(), u128::from(meta.ino()), meta)
        };
        #[cfg(windows)]
        let (volume, file, metadata) = {
            use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_BACKUP_SEMANTICS, FILE_ID_INFO, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
                FILE_SHARE_READ, FILE_SHARE_WRITE, FileIdInfo, GetFileInformationByHandleEx,
            };
            // Release the handle immediately. Holding an open directory
            // across the provider's lifetime can delay deletion on Windows.
            let dir = std::fs::OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(path)
                .context("task workspace is unavailable")?;
            let mut info = FILE_ID_INFO::default();
            // SAFETY: dir is open throughout the call and the buffer matches
            // FileIdInfo's layout and size.
            if unsafe {
                GetFileInformationByHandleEx(
                    dir.as_raw_handle(),
                    FileIdInfo,
                    (&mut info as *mut FILE_ID_INFO).cast(),
                    std::mem::size_of::<FILE_ID_INFO>() as u32,
                )
            } == 0
            {
                return Err(std::io::Error::last_os_error())
                    .context("cannot verify task workspace");
            }
            (
                info.VolumeSerialNumber,
                u128::from_le_bytes(info.FileId.Identifier),
                dir.metadata()?,
            )
        };
        anyhow::ensure!(metadata.is_dir(), "task workspace is unavailable");
        Ok(Self {
            volume,
            file,
            created: metadata.created().ok(),
        })
    }
}

impl LauncherBackend {
    pub(super) fn create_task_workspace(
        &self,
        project_id: Uuid,
        id: Uuid,
        prompt: String,
        base_branch: Option<String>,
    ) -> anyhow::Result<ResponsePayload> {
        anyhow::ensure!(
            !id.is_nil() && !project_id.is_nil(),
            "missing task or project"
        );
        anyhow::ensure!(
            !self.tasks.removed_session_ids.lock().contains(&id),
            "the session was removed"
        );
        let project = {
            let state = self.tasks.task_state.lock();
            if let Some(session) = state.sessions.iter().find(|s| s.id == id) {
                anyhow::ensure!(session.project_id == project_id, "task project changed");
                if let SessionWorkspace::Worktree { path, branch } = &session.workspace {
                    return Ok(ResponsePayload::Workspace {
                        result: WorkspaceResult::WorktreeCreated {
                            worktree: launcher_protocol::git::CreatedWorktree {
                                path: path.clone(),
                                branch: branch.clone(),
                            },
                        },
                    });
                }
                anyhow::ensure!(!session.has_started(), "the task already has a workspace");
            }
            state
                .projects
                .iter()
                .find(|p| p.id == project_id && !p.is_projectless())
                .context("the project is unavailable")?
                .path
                .clone()
        };
        let op = Operation::task_workspace(id, project_id);
        if let Some(result) = self.tasks.task_store.replay_operation(&op)? {
            return Ok(result);
        }
        anyhow::ensure!(
            !self.tasks.sessions.lock().contains_key(&id),
            "the task is already running"
        );
        self.tasks.task_store.begin_external(&op)?;
        let result =
            crate::worktree::create(&project, project_id, id, &prompt, base_branch.as_deref()).map(
                |worktree| ResponsePayload::Workspace {
                    result: WorkspaceResult::WorktreeCreated { worktree },
                },
            );
        self.tasks
            .task_store
            .finish_external(&op, result.as_ref().ok())?;
        result
    }

    pub(super) fn resolve_runtime_target(
        &self,
        id: Uuid,
        project_id: Uuid,
        provider: ProviderKind,
        options: &mut DriverStartOptions,
    ) -> anyhow::Result<SessionWorkspace> {
        anyhow::ensure!(
            !id.is_nil() && !project_id.is_nil(),
            "missing task or project"
        );
        let (project, mut workspace, cursor) = {
            let state = self.tasks.task_state.lock();
            let session = state.sessions.iter().find(|s| s.id == id);
            if let Some(session) = session {
                anyhow::ensure!(
                    session.project_id == project_id && session.provider == provider,
                    "the task was moved or its provider changed"
                );
            }
            let project = state
                .projects
                .iter()
                .find(|p| p.id == project_id)
                .map(|p| p.path.clone());
            (
                project,
                session.map(|s| s.workspace.clone()).unwrap_or_default(),
                session.and_then(|s| s.provider_cursor.clone()),
            )
        };
        if let Some(ResponsePayload::Workspace {
            result: WorkspaceResult::WorktreeCreated { worktree },
        }) = self
            .tasks
            .task_store
            .replay_operation(&Operation::task_workspace(id, project_id))?
        {
            workspace = SessionWorkspace::Worktree {
                path: worktree.path,
                branch: worktree.branch,
            };
        }
        let root = project.context("project no longer available")?;
        let cwd = match &workspace {
            SessionWorkspace::Local => root,
            SessionWorkspace::NewWorktree { .. } => bail!("task worktree has not been created"),
            SessionWorkspace::Worktree { path, .. } => path.clone(),
        };
        anyhow::ensure!(cwd.is_dir(), "task workspace is unavailable");
        options.cwd = cwd;
        options.provider_cursor = cursor;
        Ok(workspace)
    }
}
