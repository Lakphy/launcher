use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

use crate::model::{AgentSession, MessageRole};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, TS)]
pub struct ComposerDraftAttachment {
    #[ts(type = "string")]
    pub path: PathBuf,
    pub mention: String,
    pub name: String,
    pub is_dir: bool,
    pub is_image: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub tag: Option<crate::attachments::PathTag>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob_reference: Option<String>,
}

impl From<ComposerDraftAttachment> for crate::model::MessageAttachment {
    fn from(item: ComposerDraftAttachment) -> Self {
        let ComposerDraftAttachment {
            path,
            mention,
            name,
            is_dir,
            is_image,
            tag,
            blob_reference,
        } = item;
        Self {
            path,
            mention,
            name,
            is_dir,
            is_image,
            tag,
            blob_reference,
        }
    }
}

impl From<crate::model::MessageAttachment> for ComposerDraftAttachment {
    fn from(item: crate::model::MessageAttachment) -> Self {
        let crate::model::MessageAttachment {
            path,
            mention,
            name,
            is_dir,
            is_image,
            tag,
            blob_reference,
        } = item;
        Self {
            path,
            mention,
            name,
            is_dir,
            is_image,
            tag,
            blob_reference,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize, TS)]
pub struct ComposerDraft {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<ComposerDraftAttachment>,
}

impl ComposerDraft {
    pub fn is_empty(&self) -> bool {
        self.text.is_empty() && self.attachments.is_empty()
    }

    /// A pending tag belongs to a live editor and transfer. A saved draft
    /// has no way to resume it. Remove only verified U+FFFC intervals, not
    /// arbitrary text at stale offsets, and rebase later UTF-16 path tags.
    pub fn strip_pending_paths(&mut self) {
        use crate::attachments::PathSource;
        if !self.attachments.iter().any(|item| {
            item.tag
                .as_ref()
                .is_some_and(|t| t.source == PathSource::Pending)
        }) {
            return;
        }
        let mut remaining = self.text.as_str();
        let mut text = String::with_capacity(remaining.len());
        let mut offset = 0;
        let mut removed = 0;
        self.attachments.retain_mut(|item| {
            let Some(tag) = item.tag.as_mut() else {
                return true;
            };
            if tag.source != PathSource::Pending {
                tag.start = tag.start.saturating_sub(removed);
                tag.end = tag.end.saturating_sub(removed);
                return true;
            }
            while offset < tag.start && !remaining.is_empty() {
                let ch = remaining.chars().next().unwrap();
                text.push(ch);
                remaining = &remaining[ch.len_utf8()..];
                offset += ch.len_utf16();
            }
            if offset == tag.start
                && tag.end == offset + 1
                && let Some(rest) = remaining.strip_prefix('\u{fffc}')
            {
                remaining = rest;
                offset += 1;
                removed += 1;
            }
            false
        });
        text.push_str(remaining);
        // A paste consisting exclusively of pending files also inserts a
        // single space between each pair. Do not create a whitespace draft.
        if self.attachments.is_empty()
            && removed > 1
            && text.len() == removed - 1
            && self.text.split(' ').all(|entry| entry == "\u{fffc}")
        {
            text.clear();
        }
        self.text = text;
    }

    /// A content version covers the text and the ordered attachment metadata.
    /// This avoids transmitting the entire previous draft on every edit.
    pub fn version(&self) -> serde_json::Result<String> {
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        use ring::digest::{SHA256, digest};
        Ok(URL_SAFE_NO_PAD.encode(digest(&SHA256, &serde_json::to_vec(self)?)))
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize, TS)]
pub struct ComposerDrafts {
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub new_sessions: HashMap<Uuid, ComposerDraft>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub sessions: HashMap<Uuid, ComposerDraft>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ComposerDraftKey {
    NewSession(Uuid),
    Session(Uuid),
}

/// Wire-safe identity for one independently persisted composer draft.
///
/// Draft updates are keyed so multiple connected clients cannot overwrite
/// unrelated drafts by sending stale whole-file snapshots.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, TS)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ComposerDraftTarget {
    NewSession {
        #[ts(type = "string")]
        project_id: Uuid,
    },
    Session {
        #[ts(type = "string")]
        session_id: Uuid,
    },
}

impl From<ComposerDraftKey> for ComposerDraftTarget {
    fn from(key: ComposerDraftKey) -> Self {
        match key {
            ComposerDraftKey::NewSession(project_id) => Self::NewSession { project_id },
            ComposerDraftKey::Session(session_id) => Self::Session { session_id },
        }
    }
}

impl From<ComposerDraftTarget> for ComposerDraftKey {
    fn from(target: ComposerDraftTarget) -> Self {
        match target {
            ComposerDraftTarget::NewSession { project_id } => Self::NewSession(project_id),
            ComposerDraftTarget::Session { session_id } => Self::Session(session_id),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, TS)]
pub struct ComposerDraftChange {
    pub target: ComposerDraftTarget,
    /// `None` removes the target. Empty drafts are normalized to removal too.
    pub draft: Option<ComposerDraft>,
}

/// Compare a native content digest or the observed value from a client
/// that does not share Rust's exact JSON serialization.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, TS)]
#[serde(untagged)]
pub enum ExpectedDraft {
    Version(String),
    Content(ComposerDraft),
}

/// Compare against the last acknowledged value of this key. A null
/// expectation means that the key was absent. A write whose reply was lost can
/// be corrected with the same write id until another writer takes its place.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ConditionalDraftChange {
    pub change: ComposerDraftChange,
    pub expected: Option<ExpectedDraft>,
    pub write_id: Uuid,
}

impl ComposerDraftKey {
    pub fn for_session(session: &AgentSession) -> Self {
        if session.has_started() {
            Self::Session(session.id)
        } else {
            Self::NewSession(session.project_id)
        }
    }
}

impl ComposerDrafts {
    pub fn strip_pending_paths(&mut self) {
        for drafts in [&mut self.sessions, &mut self.new_sessions] {
            drafts.retain(|_, draft| {
                draft.strip_pending_paths();
                !draft.is_empty()
            });
        }
    }

    pub fn get_for(&self, session: &AgentSession) -> Option<&ComposerDraft> {
        self.get(ComposerDraftKey::for_session(session))
    }

    pub fn get(&self, key: ComposerDraftKey) -> Option<&ComposerDraft> {
        match key {
            ComposerDraftKey::NewSession(project_id) => self.new_sessions.get(&project_id),
            ComposerDraftKey::Session(session_id) => self.sessions.get(&session_id),
        }
    }

    pub fn set(&mut self, key: ComposerDraftKey, draft: ComposerDraft) -> bool {
        let (drafts, id) = match key {
            ComposerDraftKey::NewSession(project_id) => (&mut self.new_sessions, project_id),
            ComposerDraftKey::Session(session_id) => (&mut self.sessions, session_id),
        };
        if draft.is_empty() {
            drafts.remove(&id).is_some()
        } else if drafts.get(&id) == Some(&draft) {
            false
        } else {
            drafts.insert(id, draft);
            true
        }
    }

    pub fn remove(&mut self, key: ComposerDraftKey) -> bool {
        match key {
            ComposerDraftKey::NewSession(project_id) => {
                self.new_sessions.remove(&project_id).is_some()
            }
            ComposerDraftKey::Session(session_id) => self.sessions.remove(&session_id).is_some(),
        }
    }

    pub fn move_to_empty(
        &mut self,
        source: ComposerDraftKey,
        destination: ComposerDraftKey,
    ) -> bool {
        if source == destination || self.get(destination).is_some_and(|draft| !draft.is_empty()) {
            return false;
        }
        let Some(draft) = self.get(source).cloned() else {
            return false;
        };
        self.remove(source);
        self.set(destination, draft)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, TS)]
pub struct SessionMessageMatch {
    pub session_id: Uuid,
    pub source: MessageRole,
    pub snippet: String,
}
