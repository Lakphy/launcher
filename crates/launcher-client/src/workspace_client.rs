use launcher_protocol::provider_session::{ProviderSessionFork, ProviderSessionForkRequest};
use launcher_protocol::{Command, ResponsePayload, WorkspaceOperation, WorkspaceResult};
use uuid::Uuid;

use crate::client::MissingReply;
use crate::{DaemonClient, DaemonSupervisor};

/// Recovery data belongs to the daemon and has a separate revision from the
/// file's version. Adopting it does not authorize overwriting a newer file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditorDraft {
    pub revision: Uuid,
    pub base_version: String,
    pub content: String,
}

/// Typed convenience wrapper around daemon-owned filesystem and Git RPCs.
#[derive(Clone)]
pub struct WorkspaceClient {
    client: DaemonClient,
    supervisor: Option<DaemonSupervisor>,
}

impl WorkspaceClient {
    pub fn new(client: DaemonClient) -> Self {
        Self {
            client,
            supervisor: None,
        }
    }

    /// Keep the original connection pinned throughout a multi-step action.
    /// Only read-only receipt lookups may follow a same-epoch reconnect.
    pub fn supervised(supervisor: &DaemonSupervisor) -> Self {
        Self {
            client: supervisor.client(),
            supervisor: Some(supervisor.clone()),
        }
    }

    /// The connection pinned for this operation, even if the supervisor reconnects.
    pub fn connection(&self) -> &DaemonClient {
        &self.client
    }

    pub fn ensure_project(
        &self,
        path: std::path::PathBuf,
    ) -> anyhow::Result<launcher_protocol::model::Project> {
        if !self
            .client
            .daemon_info()
            .capabilities
            .iter()
            .any(|v| v == "hostWorkspace")
        {
            anyhow::bail!("Update the daemon to register a project on this host.");
        }
        match self.request(WorkspaceOperation::EnsureProject { path })? {
            WorkspaceResult::Project { project } => Ok(project),
            _ => anyhow::bail!("Unexpected project registration response"),
        }
    }

    pub fn supports_editor_drafts(&self) -> bool {
        self.client
            .daemon_info()
            .capabilities
            .iter()
            .any(|c| c == "editorDrafts")
    }

    pub fn read_editor_draft(
        &self,
        root: &std::path::Path,
        relative_path: &std::path::Path,
    ) -> anyhow::Result<Option<EditorDraft>> {
        self.draft_request(WorkspaceOperation::ReadEditorDraft {
            root: root.to_owned(),
            relative_path: relative_path.to_owned(),
        })
    }

    pub fn put_editor_draft(
        &self,
        root: &std::path::Path,
        relative_path: &std::path::Path,
        expected_revision: Option<Uuid>,
        base_version: String,
        content: Option<String>,
    ) -> anyhow::Result<Option<EditorDraft>> {
        anyhow::ensure!(
            !base_version.is_empty() && (content.is_some() || expected_revision.is_some()),
            "A draft version is required"
        );
        let editing = content.is_some();
        let result = self.draft_request(WorkspaceOperation::PutEditorDraft {
            root: root.to_owned(),
            relative_path: relative_path.to_owned(),
            expected_revision,
            base_version,
            content,
        })?;
        anyhow::ensure!(
            editing == result.is_some(),
            "Unconfirmed editor draft update"
        );
        Ok(result)
    }

    fn draft_request(&self, operation: WorkspaceOperation) -> anyhow::Result<Option<EditorDraft>> {
        anyhow::ensure!(
            self.supports_editor_drafts(),
            "Update the daemon to share editor drafts"
        );
        match self.request(operation)? {
            WorkspaceResult::EditorDraft {
                revision: None,
                base_version: None,
                content: None,
            } => Ok(None),
            WorkspaceResult::EditorDraft {
                revision: Some(revision),
                base_version: Some(base_version),
                content: Some(content),
            } if !base_version.is_empty() => Ok(Some(EditorDraft {
                revision,
                base_version,
                content,
            })),
            _ => anyhow::bail!("Invalid editor draft response"),
        }
    }

    pub fn request(&self, operation: WorkspaceOperation) -> anyhow::Result<WorkspaceResult> {
        let info = self.client.daemon_info();
        // An older daemon ignores unknown JSON fields. Never downgrade a
        // guarded save to an unconditional write after a host replacement.
        if matches!(
            operation,
            WorkspaceOperation::WriteTextFile {
                expected_version: Some(_),
                ..
            }
        ) && !info.capabilities.iter().any(|cap| cap == "versionedFiles")
        {
            anyhow::bail!("This daemon cannot verify the file version. Your edits were not saved.");
        }
        let track = operation.is_mutation()
            && info
                .capabilities
                .iter()
                .any(|cap| cap == "workspaceReceipts");
        let id = Uuid::new_v4();
        let response = self.client.request_on_socket(
            id,
            Uuid::nil(),
            Uuid::nil(),
            Command::Workspace { operation },
            None,
        );
        let response = match response {
            Err(error) if track && error.is::<MissingReply>() => self.await_mutation(id)?,
            other => other?,
        };
        match response {
            ResponsePayload::Workspace { result } => Ok(result),
            _ => anyhow::bail!("launcher-daemon returned an invalid workspace response"),
        }
    }

    // A timeout is not a refusal. Keep the checkout reserved while the
    // daemon resolves this ID. Never resend the write, even on a new socket.
    fn await_mutation(&self, request_id: Uuid) -> anyhow::Result<ResponsePayload> {
        let unknown = || {
            anyhow::anyhow!(
                "Could not confirm workspace operation {request_id}. Check the workspace before retrying."
            )
        };
        let client = if self.client.is_disconnected() {
            let supervisor = self.supervisor.as_ref().ok_or_else(unknown)?;
            let replacement = supervisor
                .subscribe_clients()
                .recv_timeout(std::time::Duration::from_secs(5))
                .map_err(|_| unknown())?;
            let original = self.client.daemon_info();
            let current = replacement.daemon_info();
            if original.epoch.is_none()
                || current.epoch != original.epoch
                || current.instance_id != original.instance_id
            {
                return Err(unknown());
            }
            replacement
        } else {
            self.client.clone()
        };
        client
            .request(
                Uuid::nil(),
                Uuid::nil(),
                Command::Workspace {
                    operation: WorkspaceOperation::AwaitMutation { request_id },
                },
            )
            .map_err(|error| {
                if error.is::<MissingReply>() {
                    unknown()
                } else {
                    error
                }
            })
    }

    pub fn fork_provider_session(
        &self,
        request: ProviderSessionForkRequest,
    ) -> anyhow::Result<ProviderSessionFork> {
        match self.client.request(
            Uuid::nil(),
            Uuid::nil(),
            Command::ForkProviderSession { request },
        )? {
            ResponsePayload::ProviderSessionForked { result } => Ok(result),
            _ => anyhow::bail!("launcher-daemon returned an invalid provider-fork response"),
        }
    }
}
