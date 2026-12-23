use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use ts_rs::TS;

pub const ATTACHMENT_SCHEME: &str = "launcher-attachment:";
pub const MAX_ATTACHMENT_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_ATTACHMENT_FILES: usize = 4_096;

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum AttachmentUpload {
    File { data_base64: String },
    Directory { entries: Vec<AttachmentUploadEntry> },
}

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentUploadEntry {
    #[ts(type = "string")]
    pub relative_path: PathBuf,
    pub data_base64: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct StoredAttachment {
    pub reference: String,
    #[ts(type = "string")]
    pub path: PathBuf,
    pub name: String,
    pub is_dir: bool,
}

/// Half-open offsets in UTF-16 code units, shared by persisted messages,
/// composer drafts and all three editors. Untagged attachments predate inline paths.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct PathTag {
    pub id: String,
    pub start: usize,
    pub end: usize,
    pub source: PathSource,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub enum PathSource {
    Original,
    Managed,
    Pending,
}

pub const TRANSFER_CHUNK_BYTES: usize = 256 * 1024;

/// Decimal strings avoid losing host file IDs in JSON clients.
#[derive(Clone, Debug, Deserialize, Serialize, TS)]
pub struct FileIdentity {
    pub entry: String,
    pub target: String,
}

/// The first entry describes the root (empty components). A directory's
/// descendants are in parent-before-child order, including empty directories.
#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct TransferEntry {
    pub components: Vec<String>,
    pub is_dir: bool,
    pub size: usize,
}

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum TransferOperation {
    /// An absent identity denotes an explicit selection on the daemon host.
    ResolvePath {
        path: PathBuf,
        identity: Option<FileIdentity>,
    },
    BeginUpload {
        name: String,
        entries: Vec<TransferEntry>,
    },
    BeginDownload {
        path: PathBuf,
    },
    WriteChunk {
        id: uuid::Uuid,
        offset: usize,
        data: String,
    },
    ReadChunk {
        id: uuid::Uuid,
        offset: usize,
    },
    Status {
        id: uuid::Uuid,
    },
    Finish {
        id: uuid::Uuid,
    },
    Cancel {
        id: uuid::Uuid,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum TransferResult {
    Ready {
        id: uuid::Uuid,
        name: String,
        entries: Vec<TransferEntry>,
    },
    Progress {
        offset: usize,
        total: usize,
    },
    Chunk {
        offset: usize,
        data: String,
    },
    Resolved {
        path: PathBuf,
        name: String,
        is_dir: bool,
        reference: Option<String>,
    },
    Done,
}
