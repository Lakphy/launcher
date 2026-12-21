//! Child output stays on the background-work channel even when it arrives
//! between two deltas of a foreground answer.

use super::DriverEventSink;
use crate::model::{
    BackgroundWorkEvent, BackgroundWorkItem, BackgroundWorkKey, BackgroundWorkKind,
    BackgroundWorkStatus, DriverEvent, unix_time_millis,
};
use serde_json::Value;
use sha2::{Digest, Sha256};

// A native tool can return many MiB in one result. Keep individual wire
// events small without imposing the transcript card's display limit on logs.
const OUTPUT_CHUNK: usize = 64 * 1024;

/// Some providers stream a result and repeat all or part of it at completion.
/// Recognize a complete prefix without holding another copy of each live log.
#[derive(Default)]
pub(super) struct StreamedText {
    bytes: usize,
    digest: Sha256,
}

impl StreamedText {
    pub(super) fn push(&mut self, text: &str) {
        self.bytes += text.len();
        self.digest.update(text);
    }

    pub(super) fn missing_suffix(self, snapshot: &str) -> Option<&str> {
        if self.bytes == 0 {
            return Some(snapshot);
        }
        let (prefix, suffix) = snapshot.split_at_checked(self.bytes)?;
        (self.digest.finalize() == Sha256::digest(prefix)).then_some(suffix)
    }
}

/// Providers may mix text, private reasoning, binaries and metadata in a
/// content array. Only the explicit public text belongs in a child's log.
pub(super) fn public_text(content: &Value) -> impl Iterator<Item = &str> {
    content
        .as_str()
        .into_iter()
        .chain(
            content
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|block| match block.get("type")?.as_str()? {
                    "text" | "inputText" => block.get("text")?.as_str(),
                    _ => None,
                }),
        )
}

pub(super) fn append_result(events: &impl DriverEventSink, id: &str, content: &Value) -> bool {
    let mut emitted = false;
    for text in public_text(content).filter(|text| !text.is_empty()) {
        append(events, id, text);
        if !text.ends_with('\n') {
            append(events, id, "\n");
        }
        emitted = true;
    }
    emitted
}

pub(super) fn text_fingerprint(text: &str) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hash = DefaultHasher::new();
    text.trim().hash(&mut hash);
    hash.finish()
}

pub(super) fn field<'a>(value: &'a Value, name: &str) -> Option<&'a str> {
    value.get(name)?.as_str().filter(|s| !s.trim().is_empty())
}

pub(super) fn new(
    id: &str,
    title: Option<&str>,
    origin: Option<&str>,
    status: BackgroundWorkStatus,
) -> BackgroundWorkItem {
    let title = title
        .and_then(|s| s.trim().lines().next())
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(120).collect::<String>())
        .unwrap_or_else(|| tr!("background.subagent"));
    let mut item = BackgroundWorkItem::new(BackgroundWorkKind::Subagent, id, title, status);
    item.origin_activity_id = origin.map(str::to_owned);
    item
}

pub(super) fn publish(events: &impl DriverEventSink, mut item: BackgroundWorkItem) {
    item.updated_at_ms = unix_time_millis();
    if !item.status.is_live() {
        item.can_stop = false;
        item.duration_ms
            .get_or_insert(item.updated_at_ms.saturating_sub(item.started_at_ms));
    }
    let _ = events.send(DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(
        item,
    )));
}

pub(super) fn append(events: &impl DriverEventSink, id: &str, mut delta: &str) {
    while !delta.is_empty() {
        let end = delta.floor_char_boundary(OUTPUT_CHUNK);
        if events
            .send(DriverEvent::BackgroundWork(
                BackgroundWorkEvent::OutputDelta {
                    key: BackgroundWorkKey::new(BackgroundWorkKind::Subagent, id),
                    delta: delta[..end].to_owned(),
                },
            ))
            .is_err()
        {
            break;
        }
        delta = &delta[end..];
    }
}

pub(super) fn stop_failed(
    events: &impl DriverEventSink,
    key: BackgroundWorkKey,
    control_id: String,
    message: String,
) {
    let _ = events.send(DriverEvent::BackgroundWork(
        BackgroundWorkEvent::StopFailed {
            key,
            control_id: Some(control_id),
            message,
        },
    ));
}
