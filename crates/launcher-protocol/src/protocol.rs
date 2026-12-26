use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use ts_rs::TS;
use uuid::Uuid;

use crate::attachments::{AttachmentUpload, StoredAttachment};
use crate::computer_use::ComputerPermissions;
use crate::model::{
    AgentSession, BackgroundWorkItem, GoalOperation, Project, ProviderKind, ProviderProbe,
    ProviderResumeCursor, ProviderSessionHistory, ProviderSessionSummary, UserInputAnswer,
};
use crate::persistence::{
    ComposerDraftChange, ComposerDraftTarget, ComposerDrafts, ConditionalDraftChange,
    SessionMessageMatch,
};
use crate::provider_inspect::{ProviderInspectSnapshot, ProviderMcpConfig, ProviderSkillDocument};
use crate::provider_session::{ProviderSessionFork, ProviderSessionForkRequest};
use crate::settings::DaemonSettings;
use crate::usage::PlanUsage;
use crate::usage_history::{UsageHistory, UsageWindow};
use crate::workspace::{WorkspaceOperation, WorkspaceResult};

pub const PROTOCOL_VERSION: u32 = 9;
pub const REQUEST_QUEUE_FULL: &str = "daemon request queue is full; retry later";
pub const MAX_HANDSHAKE_MESSAGE_BYTES: usize = 64 * 1024;
/// A full 256-cursor page (including u64::MAX sequences) fits below 64 KiB.
/// Pages share the handshake limit and are only accepted after authentication.
pub const RESUME_PAGE_SIZE: usize = 256;
pub const MAX_RESUME_PAGES: u16 = 32;
pub const MAX_WIRE_MESSAGE_BYTES: usize = 48 * 1024 * 1024;
pub const DAEMON_TOKEN_ENV: &str = "LAUNCHER_DAEMON_TOKEN";
pub const DAEMON_ADDRESS_ENV: &str = "LAUNCHER_DAEMON_ADDRESS";
pub const APP_EXECUTABLE_ENV: &str = "LAUNCHER_APP_EXECUTABLE";

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct DaemonReady {
    pub address: String,
    pub protocol_version: u32,
    pub pid: u32,
}

/// Build information supplied by the executable, never inferred from a library version.
#[derive(Clone, Debug)]
pub struct DaemonIdentity {
    pub instance_id: Option<Uuid>,
    pub release_version: String,
    pub build_id: Option<String>,
    pub installation_kind: InstallationKind,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub enum InstallationKind {
    DesktopBundled,
    Standalone,
    Managed,
    #[serde(other)]
    Unknown,
}

/// Public, authenticated metadata. This projection deliberately excludes login tickets.
/// Older v9 servers report a library version in `daemon_version`, not a release.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct DaemonInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub instance_id: Option<Uuid>,
    /// Identity of the task database, independent of the managed instance and worker epoch.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub store_id: Option<Uuid>,
    pub protocol_version: u32,
    pub daemon_version: String,
    pub release_version: Option<String>,
    pub build_id: Option<String>,
    pub epoch: Option<Uuid>,
    pub installation_kind: Option<InstallationKind>,
    pub capabilities: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ClientMessage {
    Hello {
        protocol_version: u32,
        token: String,
        /// The previously authenticated managed instance, if pinned.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        expected_instance_id: Option<Uuid>,
        /// The previously authenticated task database, if pinned.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        expected_store_id: Option<Uuid>,
        client_id: Uuid,
        #[serde(default)]
        resume_from: Vec<ReplayCursor>,
        /// Nonempty only when cursors will follow the authenticated Hello.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        resume_pages: Option<u16>,
        /// A version query needs only the authenticated hello, without journal replay.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        probe_only: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        supports_resync: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        supports_chunks: Option<bool>,
        /// This peer understands identified steering and provider control events.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        supports_provider_receipts: Option<bool>,
        /// This client only observes queued turns and background work.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        supports_daemon_runtime: Option<bool>,
        /// Negotiated attachment socket. It carries no subscription or replay.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        transfer_only: Option<bool>,
    },
    ResumePage {
        cursors: Vec<ReplayCursor>,
    },
    Request(Request),
    Shutdown,
}

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct Request {
    pub request_id: Uuid,
    pub session_id: Uuid,
    pub runtime_id: Uuid,
    pub command: Command,
}

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct OperationReview {
    pub session_id: Uuid,
    pub operation_id: Uuid,
    pub kind: String,
    pub phase: String,
    pub expected_revision: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ReplayCursor {
    pub session_id: Uuid,
    pub runtime_id: Uuid,
    /// Identifies the daemon process that assigned `sequence`.
    pub epoch: Uuid,
    pub sequence: u64,
}

/// Only sent to the connection which opted into progress for this request.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub enum ProviderUpdateStage {
    Installing,
    InstallingNpm,
    Verifying,
}

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ProviderUpdateFailure {
    TimedOut,
    Cancelled,
    Failed { message: String },
}

/// Live terminal directory. The request envelope uses terminal_id as
/// session_id and a different, per-shell runtime_id. A terminal is never an
/// agent session, and its output cursor is independent of the chat journal.
#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct TerminalInfo {
    pub terminal_id: Uuid,
    pub runtime_id: Uuid,
    #[ts(type = "string")]
    pub cwd: PathBuf,
    pub cols: u16,
    pub rows: u16,
    pub has_writer: bool,
    pub keep_alive: bool,
    pub exited: bool,
}

/// A read-only history entry. Output is paged separately from metadata,
/// and the numeric id distinguishes repeated provider ids across runtimes.
#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct SubagentRecord {
    pub id: u64,
    pub runtime_id: Uuid,
    pub item: BackgroundWorkItem,
    pub output_bytes: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
#[derive(strum_macros::IntoStaticStr)]
pub enum Command {
    /// Resolve the daemon-owned provider runtime for an existing task.
    ///
    /// Clients use this after reconnecting or opening the same daemon from a
    /// second app. It observes the session actor without starting, replacing,
    /// or otherwise mutating the provider process.
    AttachSession,
    Start {
        options: WireDriverStartOptions,
    },
    /// The host resolves executable, workspace and resume cursor. A missing
    /// expected generation means attach-or-start, never replace.
    StartTask {
        project_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        expected_runtime_id: Option<Uuid>,
        options: WireDriverStartOptions,
    },
    ReadRuntimeOptions,
    Prompt {
        prompt: String,
        /// The ids the submitting client already gave this turn and its user
        /// message. The daemon republishes them with the submission so every
        /// other client attached to the runtime mirrors the same rows instead
        /// of minting its own; older clients omit them and the daemon mints.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<Uuid>,
        /// Compare the expected effective configuration under the session
        /// gate before accepting this turn, also on a warm remote runtime.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        context: Option<Box<TurnContext>>,
    },
    Steer {
        prompt: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        turn_id: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        submission: Option<Box<crate::model::QueuedMessage>>,
        /// Enforce the same settings barrier as a new turn. Presentation
        /// remains on the submission so the queue keeps its stable ID.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        context: Option<Box<TurnContext>>,
    },
    Cancel,
    /// Stop exactly the observed turn, even if its runtime has been reused.
    CancelTurn {
        turn_id: Uuid,
    },
    CancelComputerUse,
    /// Development-only access. Credentials are single-use invitations or
    /// the host's private credential, never the ordinary daemon token.
    AuthorizeComputerUse {
        credential: Uuid,
    },
    SetComputerUse {
        enabled: bool,
    },
    RevokeComputerApp {
        bundle_id: String,
    },
    InviteComputerUse,
    WatchComputerUse {
        watching: bool,
    },
    StopComputerUse {
        turn_id: Uuid,
    },
    RefreshBackgroundWork,
    StopBackgroundWork {
        key: Value,
        control_id: String,
    },
    Respond {
        request_id: String,
        option_id: String,
    },
    RespondUserInput {
        request_id: String,
        answers: Vec<UserInputAnswer>,
    },
    /// Ask the live provider runtime to read or mutate its persisted thread
    /// goal. Fire-and-forget: the outcome arrives as a `goalUpdated` driver
    /// event, or an `error` event when the provider refuses.
    Goal {
        operation: GoalOperation,
    },
    /// Ask the live provider runtime to persist a renamed session/thread title
    /// natively (e.g. Codex `thread/name/set`, Pi `set_session_name`).
    RenameSession {
        title: String,
    },
    RunComputerTool {
        request: WireComputerToolRequest,
    },
    RejectComputerTool {
        request: WireComputerToolRequest,
        reason: String,
    },
    ApplyOptions {
        options: WireSessionOptions,
    },
    Fork {
        turns_to_remove: usize,
    },
    GetSettings,
    /// Compare only the edited fields with their observed values. Host
    /// permissions and extension keys are never writable through this API.
    PatchSettings {
        base: DaemonSettings,
        settings: DaemonSettings,
    },
    UpdateSettings {
        settings: DaemonSettings,
    },
    /// Legacy compatibility. Display locale is local to each client.
    SetLocale {
        language: String,
    },
    ProbeProvider {
        provider: ProviderKind,
        binary_override: Option<String>,
        discover_models: bool,
        probe_version: bool,
    },
    /// Only update the installation the picker actually showed.
    UpdateProviderClient {
        provider: ProviderKind,
        expected_path: PathBuf,
        /// Older v9 clients only understand ProviderProbe or an RPC error.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        report_progress: Option<bool>,
    },
    CancelProviderUpdate {
        provider: ProviderKind,
        update_request_id: Uuid,
    },
    RefreshProviderModels {
        provider: ProviderKind,
        binary_override: Option<String>,
    },
    /// Inspect one provider's platform-recognized commands, skills, MCP servers,
    /// and configuration locations on the daemon host.
    InspectProvider {
        provider: ProviderKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        project_root: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        binary_override: Option<String>,
    },
    /// Read one editable local skill (`SKILL.md`) for a provider.
    ReadProviderSkill {
        provider: ProviderKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        project_root: Option<PathBuf>,
        path: String,
    },
    /// Create or update one local skill (`SKILL.md`) for a provider.
    UpsertProviderSkill {
        provider: ProviderKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        project_root: Option<PathBuf>,
        scope: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        original_path: Option<String>,
        name: String,
        description: String,
        body: String,
    },
    /// Delete one editable local skill directory for a provider.
    DeleteProviderSkill {
        provider: ProviderKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        project_root: Option<PathBuf>,
        path: String,
    },
    /// Read one editable MCP server configuration from its backing file.
    ReadProviderMcp {
        provider: ProviderKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        project_root: Option<PathBuf>,
        name: String,
        scope: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        config_path: Option<String>,
    },
    /// Create or update one MCP server entry in the provider's native config file.
    UpsertProviderMcp {
        provider: ProviderKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        project_root: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        original_name: Option<String>,
        config: ProviderMcpConfig,
    },
    /// Delete one MCP server entry from the provider's native config file.
    DeleteProviderMcp {
        provider: ProviderKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        project_root: Option<PathBuf>,
        name: String,
        scope: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        config_path: Option<String>,
    },
    /// Enable or disable one MCP server entry in the provider's native config.
    SetProviderMcpEnabled {
        provider: ProviderKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        project_root: Option<PathBuf>,
        name: String,
        scope: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        config_path: Option<String>,
        enabled: bool,
    },
    LoadQuotaHistory {
        provider: ProviderKind,
    },
    FetchPlanUsage {
        provider: ProviderKind,
        binary_override: Option<String>,
        cli_version: Option<String>,
        /// Bypass the daemon's short-lived quota cache and probe the provider immediately.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        force: bool,
    },
    ProbeComputerPermissions {
        prompt: bool,
    },
    LoadUsageHistory {
        window: UsageWindow,
        project_roots: Vec<PathBuf>,
    },
    LoadTaskState,
    SaveTaskState {
        projects: Vec<Project>,
        live_session_ids: Vec<Uuid>,
        sessions: Vec<AgentSession>,
        /// State writers that keep their own projection can skip the full echo.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        compact_ack: Option<bool>,
    },
    /// Explicitly remove one daemon-owned task. Ordinary state saves are
    /// merge-only so a stale client snapshot cannot delete tasks another
    /// client just created.
    RemoveSession,
    SessionHead,
    ReviewOperations,
    ResolveOperation {
        operation_id: Uuid,
        expected_revision: u64,
    },
    CommitSession {
        expected_revision: u64,
        session: AgentSession,
    },
    HydrateSession {
        session_id: Uuid,
    },
    ListSubagents {
        session_id: Uuid,
        before: Option<u64>,
    },
    ReadToolOutput {
        session_id: Uuid,
        output_id: Uuid,
    },
    ReadSubagentOutput {
        session_id: Uuid,
        id: u64,
        offset: u64,
    },
    SearchSessionMessages {
        query: String,
        limit: usize,
    },
    /// List one provider's resumable CLI conversations on the daemon host.
    ListProviderSessions {
        provider: ProviderKind,
        limit: usize,
    },
    /// Load the user-visible transcript for one provider-native conversation.
    LoadProviderSession {
        cursor: ProviderResumeCursor,
        cwd: PathBuf,
    },
    LoadComposerDrafts,
    SaveComposerDrafts {
        drafts: ComposerDrafts,
        generation: u64,
    },
    ApplyComposerDraftChanges {
        changes: Vec<ComposerDraftChange>,
    },
    /// Requires the conditionalDrafts capability. Successful keys commit
    /// together even when an unrelated key has a conflict.
    CompareComposerDraftChanges {
        changes: Vec<ConditionalDraftChange>,
    },
    StoreBlob {
        mime_type: String,
        #[serde(with = "base64_bytes")]
        #[ts(type = "string")]
        bytes: Vec<u8>,
    },
    Transfer {
        operation: crate::attachments::TransferOperation,
    },
    ImportAttachment {
        name: String,
        upload: AttachmentUpload,
    },
    ImportPathAttachment {
        #[ts(type = "string")]
        path: PathBuf,
    },
    ReadBlob {
        reference: String,
    },
    ReadAttachment {
        reference: String,
        path: PathBuf,
    },
    SweepBlobs,
    /// Fork a persisted task through one completed provider turn.
    ///
    /// This is intentionally a daemon-owned operation: provider-native
    /// conversation state and SQLite both live on the
    /// daemon host and must move together for remote clients.
    ForkSessionFromResponse {
        turn_count: usize,
        /// Reject a stale edit if another device has already changed the tail.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        expected_tail_id: Option<Uuid>,
    },
    ForkProviderSession {
        request: ProviderSessionForkRequest,
    },
    Workspace {
        operation: WorkspaceOperation,
    },
    OpenTerminal {
        #[ts(type = "string")]
        cwd: PathBuf,
        cols: u16,
        rows: u16,
    },
    // Only send these commands to daemons advertising terminalV2. Output
    // goes to attached connections only, including on legacy openTerminal.
    ListTerminals {
        #[ts(type = "string")]
        cwd: PathBuf,
    },
    CreateTerminal {
        #[ts(type = "string")]
        cwd: PathBuf,
        cols: u16,
        rows: u16,
    },
    AttachTerminal {
        /// Last terminalOutput.payload.sequence consumed by this emulator.
        after_sequence: u64,
        /// Explicit takeover, even when another device still has control.
        take_control: bool,
        /// Restore an interrupted writer only if nobody took over.
        claim_if_free: bool,
    },
    DetachTerminal,
    SetTerminalKeepAlive {
        keep_alive: bool,
    },
    WriteTerminal {
        #[serde(with = "base64_bytes")]
        #[ts(type = "string")]
        data: Vec<u8>,
    },
    ResizeTerminal {
        cols: u16,
        rows: u16,
    },
    CloseTerminal,
    CloseSession,
}

impl Command {
    /// Stable operation name without reading or formatting the request body.
    pub fn operation_name(&self) -> &'static str {
        match self {
            Self::Workspace { operation } => operation.into(),
            other => other.into(),
        }
    }

    /// Keep both endpoints on the same low-volume success policy. Reads,
    /// automatic saves, terminal input and polling only need slow/error logs.
    pub fn trace_rpc_success(&self) -> bool {
        match self {
            Self::Workspace { operation } => {
                operation.is_mutation()
                    || matches!(
                        operation,
                        WorkspaceOperation::GenerateCommitMessage { .. }
                            | WorkspaceOperation::CreateProjectlessWorkspace { .. }
                            | WorkspaceOperation::AwaitMutation { .. }
                    )
            }
            Self::Start { .. }
            | Self::StartTask { .. }
            | Self::Prompt { .. }
            | Self::Steer { .. }
            | Self::Cancel
            | Self::CancelTurn { .. }
            | Self::CancelComputerUse
            | Self::StopBackgroundWork { .. }
            | Self::Respond { .. }
            | Self::RespondUserInput { .. }
            | Self::RenameSession { .. }
            | Self::Fork { .. }
            | Self::ForkSessionFromResponse { .. }
            | Self::ForkProviderSession { .. }
            | Self::UpsertProviderSkill { .. }
            | Self::DeleteProviderSkill { .. }
            | Self::UpsertProviderMcp { .. }
            | Self::DeleteProviderMcp { .. }
            | Self::SetProviderMcpEnabled { .. }
            | Self::UpdateProviderClient { .. }
            | Self::CancelProviderUpdate { .. }
            | Self::PatchSettings { .. }
            | Self::UpdateSettings { .. }
            | Self::OpenTerminal { .. }
            | Self::CreateTerminal { .. }
            | Self::CloseTerminal
            | Self::CloseSession
            | Self::RemoveSession => true,
            _ => false,
        }
    }

    /// Some global requests carry the session only in the command.
    pub fn diagnostic_session(&self, envelope: Uuid) -> Uuid {
        match self {
            Self::HydrateSession { session_id }
            | Self::ListSubagents { session_id, .. }
            | Self::ReadToolOutput { session_id, .. }
            | Self::ReadSubagentOutput { session_id, .. }
            | Self::Workspace {
                operation: WorkspaceOperation::CreateWorktree { session_id, .. },
            } => *session_id,
            _ => envelope,
        }
    }

    pub fn turn_id(&self) -> Option<Uuid> {
        match self {
            Self::Prompt { turn_id, .. } | Self::Steer { turn_id, .. } => *turn_id,
            Self::CancelTurn { turn_id } | Self::StopComputerUse { turn_id } => Some(*turn_id),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct WireDriverStartOptions {
    pub provider: String,
    pub binary: PathBuf,
    pub cwd: PathBuf,
    pub mode: String,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub service_tier: Option<String>,
    pub context_window: Option<String>,
    pub agent_preset: Option<String>,
    pub computer_use_enabled: bool,
    pub provider_cursor: Option<Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct TurnContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub revision: Option<u64>,
    pub expected: WireSessionOptions,
    pub display_content: Option<String>,
    pub attachments: Vec<crate::model::MessageAttachment>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct WireSessionOptions {
    pub mode: String,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub service_tier: Option<String>,
    pub context_window: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct WireComputerToolRequest {
    pub call_id: String,
    pub tool: String,
    pub arguments: Value,
}

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct WireDriverEvent {
    pub kind: String,
    /// Origin of a successful connection, separate from the native cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub provider_instance_id: Option<Box<str>>,
    #[serde(default)]
    pub payload: Value,
}

impl WireDriverEvent {
    pub fn new(kind: impl Into<String>, payload: Value) -> Self {
        Self {
            kind: kind.into(),
            provider_instance_id: None,
            payload,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct SequencedEvent {
    pub session_id: Uuid,
    pub runtime_id: Uuid,
    /// Changes whenever the daemon restarts, so a reused runtime id can begin
    /// again at sequence one without being mistaken for an old event.
    pub epoch: Uuid,
    pub sequence: u64,
    pub event: WireDriverEvent,
}

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ServerMessage {
    Hello {
        protocol_version: u32,
        daemon_version: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        instance_id: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        store_id: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        release_version: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        build_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        epoch: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        installation_kind: Option<InstallationKind>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        capabilities: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        remembered_session: Option<String>,
    },
    Rejected {
        message: String,
    },
    Response {
        request_id: Uuid,
        outcome: ResponseOutcome,
    },
    ProviderUpdateProgress {
        request_id: Uuid,
        stage: ProviderUpdateStage,
    },
    /// Concatenate in index order to reconstruct one response. Each chunk is
    /// UTF-8 text, each connection owns its fragments, and the cap is 64 MiB.
    ResponseChunk {
        request_id: Uuid,
        index: u32,
        last: bool,
        data: String,
    },
    Event(SequencedEvent),
    /// No tail replay for these sessions. Rehydrate before consuming live events.
    ResyncRequired {
        session_ids: Vec<Uuid>,
    },
    /// The daemon-owned project/task catalog changed through another client.
    /// Clients should invalidate their lightweight task-state snapshot; live
    /// runtime events continue through [`Self::Event`].
    TaskStateChanged {
        revision: u64,
        #[serde(default)]
        session_ids: Vec<Uuid>,
    },
    /// Daemon-owned settings changed (for example, enabled/disabled providers).
    /// Clients should refresh their settings snapshot.
    SettingsChanged {
        revision: u64,
    },
    /// Provider-scoped configuration (skills or MCP servers) changed through
    /// another client. Clients should refresh provider inspections and
    /// composer command sources.
    ProviderConfigChanged {
        provider: ProviderKind,
    },
    /// Persisted composer drafts changed through another client.
    ComposerDraftsChanged {
        revision: u64,
    },
    /// The daemon recorded a fresh quota observation for `provider` (either
    /// from its background scheduler, a manual probe, or a live driver stream).
    QuotaUpdated {
        provider: ProviderKind,
    },
    ShuttingDown,
}

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ResponseOutcome {
    Ok { payload: ResponsePayload },
    Error { error: RpcError },
}

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ResponsePayload {
    Ack,
    SubagentHistory {
        entries: Vec<SubagentRecord>,
        next_before: Option<u64>,
    },
    ToolOutput {
        output: Option<String>,
    },
    SubagentOutput {
        text: String,
        next_offset: Option<u64>,
        total_bytes: u64,
    },
    TerminalList {
        terminals: Vec<TerminalInfo>,
    },
    SessionRuntime {
        runtime_id: Option<Uuid>,
        supports_steer: bool,
        /// These are live controls, not transcript rows. A hydrated cursor
        /// can already cover their events while the provider is still waiting.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pending_challenges: Option<Vec<SequencedEvent>>,
        /// Latest subagent upserts at the attachment watermark. Do not
        /// advance the transcript cursor past interleaved text or controls.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        subagents: Option<Vec<SequencedEvent>>,
    },
    Started {
        supports_steer: bool,
    },
    RuntimeOptions {
        options: WireSessionOptions,
        revision: u64,
        restart_required: bool,
    },
    OptionsApplied {
        applied: bool,
        /// Monotonic within this runtime, including changes back to an old value.
        #[serde(default)]
        revision: u64,
        #[serde(default)]
        fields: std::collections::BTreeMap<String, String>,
    },
    Cursor {
        cursor: Option<Value>,
    },
    Settings {
        settings: DaemonSettings,
    },
    ProviderProbe {
        probe: ProviderProbe,
        version: Option<String>,
    },
    /// The installer failed, but it may already have replaced the executable.
    ProviderUpdateFailed {
        probe: ProviderProbe,
        version: Option<String>,
        failure: ProviderUpdateFailure,
    },
    ProviderInspection {
        snapshot: ProviderInspectSnapshot,
    },
    ProviderSkillDocument {
        document: ProviderSkillDocument,
    },
    ProviderMcpConfig {
        config: ProviderMcpConfig,
    },
    QuotaHistory {
        samples: Vec<crate::usage::QuotaSample>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        providers_with_data: Option<Vec<ProviderKind>>,
    },
    PlanUsage {
        usage: Option<PlanUsage>,
    },
    ComputerUseInvite {
        credential: Uuid,
    },
    ComputerPermissions {
        permissions: ComputerPermissions,
    },
    UsageHistory {
        history: UsageHistory,
    },
    TaskState {
        projects: Vec<Project>,
        sessions: Vec<AgentSession>,
        default_cwd: PathBuf,
        projectless_root: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        home_directory: Option<PathBuf>,
    },
    TaskStateSaved {
        sessions: Vec<AgentSession>,
    },
    ReviewOperations {
        operations: Vec<OperationReview>,
    },
    SessionHead {
        revision: u64,
        last_committed_seq: u64,
        earliest_seq: u64,
        deleted: bool,
    },
    Session {
        session: Option<AgentSession>,
    },
    SessionMessageMatches {
        matches: Vec<SessionMessageMatch>,
    },
    ProviderSessions {
        sessions: Vec<ProviderSessionSummary>,
    },
    ProviderSessionHistory {
        history: ProviderSessionHistory,
    },
    ComposerDrafts {
        drafts: ComposerDrafts,
    },
    /// These targets were left unchanged. All other changes were accepted.
    DraftConflicts {
        targets: Vec<ComposerDraftTarget>,
    },
    BlobStored {
        reference: String,
        path: PathBuf,
    },
    Transfer {
        result: crate::attachments::TransferResult,
    },
    AttachmentStored {
        attachment: StoredAttachment,
    },
    BlobData {
        #[serde(with = "base64_bytes")]
        #[ts(type = "string")]
        bytes: Vec<u8>,
    },
    ProviderSessionForked {
        result: ProviderSessionFork,
    },
    SessionForked {
        session: AgentSession,
    },
    Workspace {
        result: WorkspaceResult,
    },
}

impl ResponsePayload {
    /// A successful transport reply can still report a failed operation.
    pub fn diagnostic_failure(&self) -> Option<&'static str> {
        match self {
            Self::ProviderUpdateFailed { failure, .. } => Some(match failure {
                ProviderUpdateFailure::TimedOut => "timeout",
                ProviderUpdateFailure::Cancelled => "cancelled",
                ProviderUpdateFailure::Failed { .. } => "installer_failed",
            }),
            Self::DraftConflicts { targets } if !targets.is_empty() => Some("draft_conflict"),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
pub struct RpcError {
    pub message: String,
}

impl From<anyhow::Error> for RpcError {
    fn from(error: anyhow::Error) -> Self {
        Self {
            message: error.to_string(),
        }
    }
}

mod base64_bytes {
    use base64::Engine as _;
    use serde::{Deserialize as _, Deserializer, Serializer};

    pub fn serialize<S>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&base64::engine::general_purpose::STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Vec<u8>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let encoded = String::deserialize(deserializer)?;
        base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_payloads_use_base64_json_strings() {
        let payload = ResponsePayload::BlobData {
            bytes: vec![0, 1, 2, 255],
        };
        let json = serde_json::to_value(&payload).unwrap();

        assert_eq!(json["bytes"], "AAEC/w==");
        let ResponsePayload::BlobData { bytes } = serde_json::from_value(json).unwrap() else {
            panic!("unexpected payload variant");
        };
        assert_eq!(bytes, vec![0, 1, 2, 255]);

        let command = Command::WriteTerminal {
            data: vec![0, 1, 2, 255],
        };
        let json = serde_json::to_value(&command).unwrap();
        assert_eq!(json["type"], "writeTerminal");
        assert_eq!(json["data"], "AAEC/w==");
        let Command::WriteTerminal { data } = serde_json::from_value(json).unwrap() else {
            panic!("unexpected command variant");
        };
        assert_eq!(data, vec![0, 1, 2, 255]);
    }

    #[test]
    fn response_fork_command_uses_stable_camel_case_fields() {
        let json = serde_json::to_value(Command::ForkSessionFromResponse {
            turn_count: 7,
            expected_tail_id: None,
        })
        .unwrap();

        assert_eq!(json["type"], "forkSessionFromResponse");
        assert_eq!(json["turnCount"], 7);
        assert_eq!(PROTOCOL_VERSION, 9);
    }

    #[test]
    fn provider_session_commands_use_stable_wire_fields() {
        let list = serde_json::to_value(Command::ListProviderSessions {
            provider: ProviderKind::Codex,
            limit: 250,
        })
        .unwrap();
        assert_eq!(list["type"], "listProviderSessions");
        assert_eq!(list["provider"], "codex");
        assert_eq!(list["limit"], 250);

        let load = serde_json::to_value(Command::LoadProviderSession {
            cursor: ProviderResumeCursor::Codex {
                thread_id: "01900000-0000-7000-8000-000000000001".into(),
            },
            cwd: PathBuf::from("/tmp/project"),
        })
        .unwrap();
        assert_eq!(load["type"], "loadProviderSession");
        assert_eq!(load["cursor"]["provider"], "codex");
        assert_eq!(
            load["cursor"]["threadId"],
            "01900000-0000-7000-8000-000000000001"
        );
        assert_eq!(load["cwd"], "/tmp/project");
    }

    #[test]
    fn handshake_and_replay_field_names_are_stable() {
        let session_id = Uuid::nil();
        let runtime_id = Uuid::from_u128(1);
        let message = ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            token: "secret".into(),
            client_id: Uuid::from_u128(2),
            resume_pages: None,
            probe_only: None,
            supports_resync: None,
            expected_instance_id: None,
            expected_store_id: Some(Uuid::from_u128(4)),
            supports_chunks: None,
            supports_provider_receipts: None,
            supports_daemon_runtime: None,
            transfer_only: None,
            resume_from: vec![ReplayCursor {
                session_id,
                runtime_id,
                epoch: Uuid::from_u128(3),
                sequence: 9,
            }],
        };
        let json = serde_json::to_value(message).unwrap();

        assert_eq!(json["type"], "hello");
        assert_eq!(json["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(json["expectedStoreId"], Uuid::from_u128(4).to_string());
        assert!(json.get("probeOnly").is_none());
        assert!(json.get("supportsProviderReceipts").is_none());
        assert_eq!(json["resumeFrom"][0]["sessionId"], session_id.to_string());
        assert_eq!(json["resumeFrom"][0]["runtimeId"], runtime_id.to_string());
        assert_eq!(
            json["resumeFrom"][0]["epoch"],
            Uuid::from_u128(3).to_string()
        );
        assert!(json.get("protocol_version").is_none());
    }

    #[test]
    fn hello_extensions_are_optional_in_both_directions() {
        let hello = serde_json::json!({
            "type": "hello", "protocolVersion": 9,
            "token": "secret", "clientId": Uuid::nil(),
        });
        assert!(matches!(
            serde_json::from_value::<ClientMessage>(hello).unwrap(),
            ClientMessage::Hello {
                resume_pages: None,
                probe_only: None,
                supports_resync: None,
                expected_instance_id: None,
                expected_store_id: None,
                supports_chunks: None,
                supports_provider_receipts: None,
                supports_daemon_runtime: None,
                transfer_only: None,
                ..
            }
        ));
        let old = serde_json::json!({
            "type": "hello", "protocolVersion": 9, "daemonVersion": "0.1.0"
        });
        let message = serde_json::from_value::<ServerMessage>(old.clone()).unwrap();
        assert_eq!(serde_json::to_value(message).unwrap(), old);

        let new = serde_json::json!({
            "type": "hello", "protocolVersion": 9, "daemonVersion": "1.2.3",
            "releaseVersion": "1.2.3", "buildId": "example", "epoch": Uuid::nil(),
            "storeId": Uuid::from_u128(4),
            "installationKind": "futureDistribution", "capabilities": ["aFutureCapability"],
            "futureField": 1,
        });
        let message = serde_json::from_value::<ServerMessage>(new).unwrap();
        assert!(matches!(
            message,
            ServerMessage::Hello {
                store_id: Some(id),
                installation_kind: Some(InstallationKind::Unknown),
                release_version: Some(version), ..
            } if version == "1.2.3" && id == Uuid::from_u128(4)
        ));
    }

    #[test]
    fn composer_draft_changes_have_stable_wire_keys() {
        let project_id = Uuid::from_u128(7);
        let command = Command::ApplyComposerDraftChanges {
            changes: vec![ComposerDraftChange {
                target: crate::persistence::ComposerDraftTarget::NewSession { project_id },
                draft: Some(crate::persistence::ComposerDraft {
                    text: "unfinished".into(),
                    attachments: Vec::new(),
                }),
            }],
        };
        let json = serde_json::to_value(command).unwrap();

        assert_eq!(json["type"], "applyComposerDraftChanges");
        assert_eq!(json["changes"][0]["target"]["type"], "newSession");
        assert_eq!(
            json["changes"][0]["target"]["projectId"],
            project_id.to_string()
        );
        assert_eq!(json["changes"][0]["draft"]["text"], "unfinished");
    }
}
