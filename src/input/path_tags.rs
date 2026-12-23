//! The editor works in UTF-8 over short labels. Persistence works in UTF-16
//! over canonical paths. No private delimiters are needed in the wire text.
use super::*;
use crate::persistence::{ComposerDraft, ComposerDraftAttachment};
use launcher_client::attachments::{PathSource, PathTag};

pub(super) type Spans = Vec<(Range<usize>, ComposerDraftAttachment)>;

fn label(name: &str) -> String {
    format!("⟦{}⟧", if name.is_empty() { "…" } else { name })
}

pub(super) fn project(draft: ComposerDraft) -> (String, Spans) {
    let mut text = String::new();
    let mut paths = Vec::new();
    let mut remaining = draft.text.as_str();
    let mut offset = 0;
    let mut legacy = Vec::new();
    for mut item in draft.attachments {
        let Some(tag) = &item.tag else {
            item.tag = Some(PathTag {
                id: uuid::Uuid::new_v4().to_string(),
                start: 0,
                end: 0,
                source: if item.blob_reference.is_some() {
                    PathSource::Managed
                } else {
                    PathSource::Original
                },
            });
            legacy.push(item);
            continue;
        };
        while offset < tag.start && !remaining.is_empty() {
            let c = remaining.chars().next().unwrap();
            text.push(c);
            remaining = &remaining[c.len_utf8()..];
            offset += c.len_utf16();
        }
        let literal = if tag.source == PathSource::Pending {
            "\u{fffc}"
        } else {
            item.path.to_str().unwrap_or_default()
        };
        if literal.is_empty()
            || offset != tag.start
            || offset + literal.encode_utf16().count() != tag.end
            || !remaining.starts_with(literal)
        {
            continue;
        }
        offset = tag.end;
        remaining = &remaining[literal.len()..];
        let start = text.len();
        text.push_str(&label(&item.name));
        paths.push((start..text.len(), item));
    }
    text.push_str(remaining);
    for item in legacy {
        if !text.is_empty() {
            text.push(' ');
        }
        let start = text.len();
        text.push_str(&label(&item.name));
        paths.push((start..text.len(), item));
    }
    (text, paths)
}

pub(super) fn expand(content: &str, paths: &Spans, range: Range<usize>) -> ComposerDraft {
    let mut draft = ComposerDraft::default();
    let mut cursor = range.start;
    let mut offset = 0;
    for (span, item) in paths {
        if span.start < cursor || span.end > range.end {
            continue;
        }
        let prefix = &content[cursor..span.start];
        draft.text.push_str(prefix);
        offset += prefix.encode_utf16().count();
        let mut item = item.clone();
        let tag = item.tag.as_mut().unwrap();
        tag.start = offset;
        let literal = if tag.source == PathSource::Pending {
            item.name.clear();
            "\u{fffc}"
        } else {
            item.path.to_str().unwrap_or_default()
        };
        draft.text.push_str(literal);
        offset += literal.encode_utf16().count();
        tag.end = offset;
        draft.attachments.push(item);
        cursor = span.end;
    }
    draft.text.push_str(&content[cursor..range.end]);
    draft
}

impl TextInput {
    pub(super) fn path_boundary(&self, offset: usize, forward: bool) -> usize {
        self.path_spans
            .iter()
            .find(|(r, _)| r.start < offset && offset < r.end)
            .map_or(offset, |(r, _)| if forward { r.end } else { r.start })
    }

    pub(super) fn path_range(&self, range: Range<usize>) -> Range<usize> {
        let start = self.path_boundary(range.start, false);
        let end = if range.is_empty() {
            start
        } else {
            self.path_boundary(range.end, true)
        };
        start..end
    }

    pub(super) fn path_selection(&self) -> String {
        expand(
            &self.content,
            &self.path_spans,
            self.path_range(self.selected_range.clone()),
        )
        .text
    }

    pub(super) fn move_paths(&mut self, range: &Range<usize>, length: usize) {
        self.path_spans.retain_mut(|(span, _)| {
            if span.end <= range.start {
                return true;
            }
            if span.start < range.end {
                return false;
            }
            span.start = span.start - range.len() + length;
            span.end = span.end - range.len() + length;
            true
        });
    }

    pub(super) fn color_paths(&mut self) {
        if self.accepts_media_paste {
            self.highlight = self
                .path_spans
                .iter()
                .map(|(span, _)| (span.clone(), TokenClass::Keyword))
                .collect();
        }
    }
}

// History stores reversible splices and the spans on the *other* side
// of each splice. Walk outward from the current editor (where this upload
// was removed), preserving subsequent typing without reviving a dead tag.
fn forget_pending_path(history: &mut EditHistory, id: &str) {
    for (stack, undo) in [(&mut history.undo, true), (&mut history.redo, false)] {
        let mut here: Option<Range<usize>> = None;
        for index in (0..stack.len()).rev() {
            let edit = &mut stack[index];
            let there = edit.paths.as_mut().and_then(|paths| {
                let at = paths.iter().position(|(_, item)| {
                    item.tag
                        .as_ref()
                        .is_some_and(|tag| tag.id == id && tag.source == PathSource::Pending)
                })?;
                let (span, _) = paths.remove(at);
                for (later, _) in &mut paths[at..] {
                    *later = later.start - span.len()..later.end - span.len();
                }
                Some(span)
            });
            let (before, after) = if undo {
                (&there, &here)
            } else {
                (&here, &there)
            };
            if let Some(span) = before {
                let rebase = |pos: usize| pos - pos.saturating_sub(span.start).min(span.len());
                let selection = &edit.selection_before;
                edit.selection_before = rebase(selection.start)..rebase(selection.end);
            }
            if let (Some(_), Some(span)) = (before, after) {
                if span.end <= edit.start {
                    edit.start -= span.len();
                }
            } else if let Some(span) = before.as_ref().or(after.as_ref()) {
                let fragment = if before.is_some() {
                    &mut edit.old
                } else {
                    &mut edit.new
                };
                // A splice trimmed across a shared prefix of two labels
                // cannot safely be reconstructed. Keep the newer steps.
                if span.start < edit.start || span.end > edit.start + fragment.len() {
                    stack.drain(..=index);
                    break;
                }
                fragment.replace_range(span.start - edit.start..span.end - edit.start, "");
            }
            here = there;
        }
        stack.retain(|edit| !edit.old.is_empty() || !edit.new.is_empty());
    }
}

impl ComposerInput {
    pub(crate) fn forget_cancelled_paths(&mut self, ids: &[String], cx: &mut Context<Self>) {
        self.input.update(cx, |input, _| {
            for id in ids {
                forget_pending_path(&mut input.history, id);
            }
        });
    }

    pub(crate) fn path_draft(&self, cx: &App) -> ComposerDraft {
        let input = self.input.read(cx);
        expand(&input.content, &input.path_spans, 0..input.content.len())
    }

    pub(crate) fn set_path_draft(&mut self, draft: ComposerDraft, cx: &mut Context<Self>) {
        let (text, spans) = project(draft);
        self.input.update(cx, |input, cx| {
            input.set_content(text, cx);
            input.path_spans = spans;
            input.color_paths();
            input.history = EditHistory::default();
            cx.notify();
        });
    }

    pub(crate) fn insert_pending_path(&mut self, id: String, name: String, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| {
            let range = input.path_range(input.selected_range.clone());
            if input.read_only {
                return;
            }
            let left = input
                .path_spans
                .iter()
                .any(|(span, _)| span.end == range.start);
            let right = input
                .path_spans
                .iter()
                .any(|(span, _)| span.start == range.end);
            let mut text = String::new();
            if left {
                text.push(' ');
            }
            let start = range.start + text.len();
            text.push_str(&label(&name));
            let end = range.start + text.len();
            if right {
                text.push(' ');
            }
            input.replace_range(range, &text, cx);
            input.path_spans.push((
                start..end,
                ComposerDraftAttachment {
                    path: Default::default(),
                    name,
                    mention: String::new(),
                    is_dir: false,
                    is_image: false,
                    tag: Some(PathTag {
                        id,
                        start: 0,
                        end: 0,
                        source: PathSource::Pending,
                    }),
                    blob_reference: None,
                },
            ));
            input.path_spans.sort_by_key(|(r, _)| r.start);
            input.color_paths();
            cx.notify();
        });
    }

    pub(crate) fn remove_path(&mut self, id: &str, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| {
            if let Some((range, _)) = input
                .path_spans
                .iter()
                .find(|(_, item)| item.tag.as_ref().is_some_and(|tag| tag.id == id))
            {
                input.replace_range(range.clone(), "", cx);
                forget_pending_path(&mut input.history, id);
            }
        });
    }

    pub(crate) fn resolve_path(
        &mut self,
        id: &str,
        resolved: ComposerDraftAttachment,
        cx: &mut Context<Self>,
    ) {
        self.input.update(cx, |input, cx| {
            let resolve = |spans: &mut Spans| {
                if let Some((_, item)) = spans
                    .iter_mut()
                    .find(|(_, a)| a.tag.as_ref().is_some_and(|tag| tag.id == id))
                {
                    *item = resolved.clone();
                    return true;
                }
                false
            };
            // Resolving is not an edit. Undo/redo restores the same identity,
            // and never inserts a placeholder the user has already removed.
            for edit in input
                .history
                .undo
                .iter_mut()
                .chain(input.history.redo.iter_mut())
            {
                if let Some(spans) = &mut edit.paths {
                    resolve(spans);
                }
            }
            if resolve(&mut input.path_spans) {
                cx.emit(InputEvent::Edited);
                cx.notify();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelling_an_upload_preserves_surrounding_typing_across_undo_and_redo() {
        let pending = ComposerDraftAttachment {
            path: Default::default(),
            mention: String::new(),
            name: "img".into(),
            is_image: false,
            is_dir: false,
            blob_reference: None,
            tag: Some(PathTag {
                id: "pending".into(),
                start: 0,
                end: 1,
                source: PathSource::Pending,
            }),
        };
        let name = label("img");
        let pasted = format!("a{name}");
        let typed = format!("{pasted}🙂");
        let mut history = EditHistory::default();
        let mut record = |text: &str, range: Range<usize>, replacement: &str, paths: Spans| {
            history.record(
                text,
                &range,
                replacement,
                range.clone(),
                false,
                Instant::now(),
            );
            history.undo.last_mut().unwrap().paths = Some(paths);
            history.seal();
        };
        let spans = vec![(1..pasted.len(), pending)];
        record("a", 1..1, &name, vec![]);
        record(&pasted, pasted.len()..pasted.len(), "🙂", spans.clone());
        record(&typed, 1..pasted.len(), "", spans);
        forget_pending_path(&mut history, "pending");
        let (restored, selection, _) = history.undo("a🙂").unwrap();
        assert_eq!(restored, "a");
        assert_eq!(selection, 1..1);
        assert!(history.undo(&restored).is_none());
        assert_eq!(history.redo(&restored).unwrap().0, "a🙂");
    }

    #[test]
    fn utf16_path_intervals_round_trip_without_interpreting_plain_paths() {
        let path = "/tmp/图 😀.png";
        let start = "看🙂 ".encode_utf16().count();
        let draft = ComposerDraft {
            text: format!("看🙂 {path}\n{path}"),
            attachments: vec![ComposerDraftAttachment {
                path: path.into(),
                mention: path.into(),
                name: "图 😀.png".into(),
                is_dir: false,
                is_image: true,
                blob_reference: None,
                tag: Some(PathTag {
                    id: "a".into(),
                    start,
                    end: start + path.encode_utf16().count(),
                    source: PathSource::Original,
                }),
            }],
        };
        let (view, spans) = project(draft.clone());
        assert_eq!(view, format!("看🙂 ⟦图 😀.png⟧\n{path}"));
        assert_eq!(expand(&view, &spans, 0..view.len()), draft);
    }
}
