//! The editor works in UTF-8 over short labels. Persistence works in UTF-16
//! over canonical paths. No private delimiters are needed in the wire text.
use super::*;
use crate::composer_complete::CommandScope;
use crate::persistence::{ComposerDraft, ComposerDraftAttachment};
use crate::theme::TagTone;
use launcher_client::attachments::{PathSource, PathTag};

pub(super) type Spans = Vec<(Range<usize>, ComposerDraftAttachment)>;

/// Non-breaking figure spaces (UAX #14 class `GL`) substituted for `⟦`/`⟧` (or
/// leading `/` / `@` sigils and trailing close slots on semantic tokens) when
/// shaping display text. They reserve room for the pill's left icon and right
/// `×` button without ever breaking across a soft-wrap boundary or mutating
/// the underlying buffer text.
const OPEN_DELIM_LEN: usize = '⟦'.len_utf8();
const CLOSE_DELIM_LEN: usize = '⟧'.len_utf8();
const OPEN_PAD: &str = "\u{2007}\u{2007}\u{2007}";
const CLOSE_PAD: &str = "\u{2007}\u{2007}\u{2007}\u{202F}";

/// A committed slash command, skill, or `@` file mention rendered as a flat
/// color-themed inline tag pill card.
#[derive(Clone, Debug, PartialEq)]
pub struct SemanticTag {
    pub range: Range<usize>,
    pub sigil_len: usize,
    pub id: String,
    pub tone: TagTone,
    pub icon: &'static str,
    pub info: SemanticTagInfo,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SemanticTagInfo {
    Command {
        name: String,
        scope: CommandScope,
        argument_hint: Option<String>,
        description: String,
    },
    Mention {
        path: String,
        is_dir: bool,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HoveredTagPayload {
    Attachment(ComposerDraftAttachment),
    Command {
        name: String,
        scope: CommandScope,
        argument_hint: Option<String>,
        description: String,
    },
    Mention {
        path: String,
        is_dir: bool,
    },
}

impl From<SemanticTagInfo> for HoveredTagPayload {
    fn from(info: SemanticTagInfo) -> Self {
        match info {
            SemanticTagInfo::Command {
                name,
                scope,
                argument_hint,
                description,
            } => Self::Command {
                name,
                scope,
                argument_hint,
                description,
            },
            SemanticTagInfo::Mention { path, is_dir } => Self::Mention { path, is_dir },
        }
    }
}

/// Hover target reported by [`TextInput`] / [`ComposerInput`] when the pointer
/// rests over any inline tag pill (pasted file, slash command, skill, or `@`
/// file mention).
#[derive(Clone, Debug, PartialEq)]
pub struct HoveredPathTag {
    pub id: String,
    pub tone: TagTone,
    pub icon: &'static str,
    pub bounds: Bounds<Pixels>,
    pub over_close: bool,
    pub payload: HoveredTagPayload,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum InlineTagSource {
    Path(usize),
    Semantic(usize),
}

#[derive(Clone, Debug)]
pub(super) struct PathTagLayout {
    pub display_range: Range<usize>,
    pub source: InlineTagSource,
    pub id: String,
    pub tone: TagTone,
    pub icon: &'static str,
    pub rects: Vec<Bounds<Pixels>>,
    pub close_bounds: Bounds<Pixels>,
}

impl PathTagLayout {
    pub(super) fn contains(&self, position: Point<Pixels>) -> bool {
        self.rects.iter().any(|rect| rect.contains(&position))
    }

    /// Anchor bounds for the floating preview card (first row of the pill).
    pub(super) fn anchor_bounds(&self) -> Bounds<Pixels> {
        self.rects.first().copied().unwrap_or(self.close_bounds)
    }
}

#[derive(Clone, Copy)]
struct DisplaySpan {
    source: InlineTagSource,
    start: usize,
    end: usize,
    open_len: usize,
    close_len: usize,
}

impl DisplaySpan {
    fn open_delta(self) -> usize {
        OPEN_PAD.len() - self.open_len
    }

    fn close_delta(self) -> usize {
        CLOSE_PAD.len() - self.close_len
    }

    fn total_delta(self) -> usize {
        self.open_delta() + self.close_delta()
    }
}

fn merged_display_spans(
    content: &str,
    path_spans: &[(Range<usize>, ComposerDraftAttachment)],
    semantic_tags: &[SemanticTag],
) -> Vec<DisplaySpan> {
    let mut spans = Vec::with_capacity(path_spans.len() + semantic_tags.len());
    for (index, (range, _)) in path_spans.iter().enumerate() {
        if range.end <= content.len()
            && range.len() >= OPEN_DELIM_LEN + CLOSE_DELIM_LEN
            && content.is_char_boundary(range.start)
            && content.is_char_boundary(range.end)
        {
            spans.push(DisplaySpan {
                source: InlineTagSource::Path(index),
                start: range.start,
                end: range.end,
                open_len: OPEN_DELIM_LEN,
                close_len: CLOSE_DELIM_LEN,
            });
        }
    }
    for (index, tag) in semantic_tags.iter().enumerate() {
        if tag.range.end <= content.len()
            && tag.range.len() > tag.sigil_len
            && content.is_char_boundary(tag.range.start)
            && content.is_char_boundary(tag.range.start + tag.sigil_len)
            && content.is_char_boundary(tag.range.end)
        {
            spans.push(DisplaySpan {
                source: InlineTagSource::Semantic(index),
                start: tag.range.start,
                end: tag.range.end,
                open_len: tag.sigil_len,
                close_len: 0,
            });
        }
    }
    spans.sort_by_key(|span| (span.start, span.end));
    let mut cursor = 0;
    spans.retain(|span| {
        if span.start < cursor {
            return false;
        }
        cursor = span.end;
        true
    });
    spans
}

fn attachment_style(item: &ComposerDraftAttachment) -> (TagTone, &'static str) {
    if is_pending(item) {
        (TagTone::Pending, "icons/cloud-upload.svg")
    } else {
        inline_tags::attachment_style(&item.name, item.is_dir, item.is_image)
    }
}

pub(super) fn is_pending(item: &ComposerDraftAttachment) -> bool {
    item.tag
        .as_ref()
        .is_some_and(|tag| tag.source == PathSource::Pending)
}

pub(super) fn display_text(
    content: &str,
    path_spans: &[(Range<usize>, ComposerDraftAttachment)],
    semantic_tags: &[SemanticTag],
) -> SharedString {
    project_display(content, path_spans, semantic_tags, |_, _| {})
}

/// The glyph run colors, pill geometry and hit testing use the exact same
/// ranges. Record them as the pads are emitted instead of reconstructing
/// and sorting all spans for each endpoint of every tag during paint.
pub(super) fn display_for_layout(input: &TextInput) -> (SharedString, Vec<PathTagLayout>) {
    if input.password || !input.has_inline_tags() {
        return (input.display_text(), Vec::new());
    }
    let mut tags = Vec::with_capacity(input.path_spans.len() + input.semantic_tags.len());
    let text = project_display(
        &input.content,
        &input.path_spans,
        &input.semantic_tags,
        |source, display_range| {
            let (id, tone, icon) = match source {
                InlineTagSource::Path(index) => {
                    let (range, item) = &input.path_spans[index];
                    let (tone, icon) = attachment_style(item);
                    let id = item
                        .tag
                        .as_ref()
                        .map(|tag| tag.id.clone())
                        .unwrap_or_else(|| format!("path-{index}-{}", range.start));
                    (id, tone, icon)
                }
                InlineTagSource::Semantic(index) => {
                    let tag = &input.semantic_tags[index];
                    (tag.id.clone(), tag.tone, tag.icon)
                }
            };
            tags.push(PathTagLayout {
                display_range,
                source,
                id,
                tone,
                icon,
                rects: Vec::new(),
                close_bounds: Bounds::default(),
            });
        },
    );
    (text, tags)
}

fn project_display(
    content: &str,
    path_spans: &[(Range<usize>, ComposerDraftAttachment)],
    semantic_tags: &[SemanticTag],
    mut record: impl FnMut(InlineTagSource, Range<usize>),
) -> SharedString {
    if path_spans.is_empty() && semantic_tags.is_empty() {
        return SharedString::new(content);
    }
    let spans = merged_display_spans(content, path_spans, semantic_tags);
    let extra: usize = spans.iter().map(|span| span.total_delta()).sum();
    let mut out = String::with_capacity(content.len() + extra);
    let mut cursor = 0;
    for span in spans {
        out.push_str(&content[cursor..span.start]);
        let start = out.len();
        out.push_str(OPEN_PAD);
        out.push_str(&content[span.start + span.open_len..span.end - span.close_len]);
        out.push_str(CLOSE_PAD);
        record(span.source, start..out.len());
        cursor = span.end;
    }
    out.push_str(&content[cursor..]);
    out.into()
}

pub(super) fn display_len(
    content: &str,
    path_spans: &[(Range<usize>, ComposerDraftAttachment)],
    semantic_tags: &[SemanticTag],
) -> usize {
    if path_spans.is_empty() && semantic_tags.is_empty() {
        return content.len();
    }
    let spans = merged_display_spans(content, path_spans, semantic_tags);
    let extra: usize = spans.iter().map(|span| span.total_delta()).sum();
    content.len() + extra
}

pub(super) fn display_offset(
    content: &str,
    path_spans: &[(Range<usize>, ComposerDraftAttachment)],
    semantic_tags: &[SemanticTag],
    offset: usize,
) -> usize {
    let offset = offset.min(content.len());
    if path_spans.is_empty() && semantic_tags.is_empty() {
        return offset;
    }
    let spans = merged_display_spans(content, path_spans, semantic_tags);
    let mut delta = 0;
    for span in spans {
        if offset <= span.start {
            return offset + delta;
        }
        let visible_end = span.end - span.close_len;
        if offset < visible_end {
            let inner = offset.saturating_sub(span.start + span.open_len);
            return span.start + delta + OPEN_PAD.len() + inner;
        }
        if offset < span.end {
            let name_len = visible_end - (span.start + span.open_len);
            return span.start + delta + OPEN_PAD.len() + name_len;
        }
        delta += span.total_delta();
    }
    offset + delta
}

pub(super) fn content_offset(
    content: &str,
    path_spans: &[(Range<usize>, ComposerDraftAttachment)],
    semantic_tags: &[SemanticTag],
    display_index: usize,
) -> usize {
    if path_spans.is_empty() && semantic_tags.is_empty() {
        return display_index.min(content.len());
    }
    let spans = merged_display_spans(content, path_spans, semantic_tags);
    let mut delta = 0;
    for span in spans {
        let disp_start = span.start + delta;
        let name_len = span.end - span.close_len - (span.start + span.open_len);
        let disp_name_start = disp_start + OPEN_PAD.len();
        let disp_name_end = disp_name_start + name_len;
        let disp_end = disp_name_end + CLOSE_PAD.len();

        if display_index <= disp_start {
            return (display_index - delta).min(content.len());
        }
        if display_index < disp_name_start {
            return span.start;
        }
        if display_index <= disp_name_end {
            return span.start + span.open_len + (display_index - disp_name_start);
        }
        if display_index <= disp_end {
            return span.end;
        }
        delta += span.total_delta();
    }
    display_index.saturating_sub(delta).min(content.len())
}

/// Adjust cached semantic tags after an in-place splice so offsets never go
/// out of bounds before the owner re-parses semantic tokens on `Edited`.
pub(super) fn adjust_semantic_tags(
    tags: &mut Vec<SemanticTag>,
    range: &Range<usize>,
    replacement_len: usize,
) {
    tags.retain_mut(|tag| {
        if tag.range.end < range.start {
            return true;
        }
        // Touching the trailing separator or overlapping the tag unfolds it.
        if tag.range.start <= range.end {
            return false;
        }
        tag.range.start = tag.range.start - range.len() + replacement_len;
        tag.range.end = tag.range.end - range.len() + replacement_len;
        true
    });
}

/// Range to splice out when the user clicks a tag's `×` button: consumes one
/// adjacent separating space so removing `/plan ` or `⟦img.png⟧` leaves clean
/// prose without stray leading or doubled spaces.
pub(super) fn removal_range(content: &str, range: &Range<usize>) -> Range<usize> {
    let mut start = range.start.min(content.len());
    let mut end = range.end.min(content.len());
    let has_trailing_space = content[end..].starts_with(' ');
    let has_leading_space = content[..start].ends_with(' ');
    let at_line_start = start == 0 || content[..start].ends_with('\n');
    let at_line_end = end == content.len() || content[end..].starts_with('\n');

    if has_trailing_space && (at_line_start || has_leading_space) {
        end += 1;
    } else if has_leading_space && at_line_end {
        start -= 1;
    } else if has_trailing_space && !has_leading_space && !at_line_start {
        // Keep the separation when removing a middle token sandwiched by text.
    }
    start..end
}

/// Walk all ordered tag ranges and soft wraps together. GPUI clones every
/// line handle for line_layouts() and scans from the first glyph for each
/// x_for_index(), so doing either per tag makes long prompts quadratic.
pub(super) fn layout_pills(layout: &TextLayout, tags: &mut Vec<PathTagLayout>) {
    if tags.is_empty() {
        return;
    }
    let bounds = layout.bounds();
    let line_height = layout.line_height();
    let mut row_top = bounds.top();
    let mut line_start = 0;
    let mut index = 0;
    for line in layout.line_layouts() {
        let line_end = line_start + line.len();
        let unwrapped = &line.unwrapped_layout;
        let row_ends = line
            .wrap_boundaries()
            .iter()
            .map(|boundary| {
                let glyph = &unwrapped.runs[boundary.run_ix].glyphs[boundary.glyph_ix];
                (line_start + glyph.index, glyph.position.x)
            })
            .chain([(line_end, unwrapped.width)]);
        let mut row_start = line_start;
        let mut row_start_x = Pixels::ZERO;
        let mut glyphs = unwrapped
            .runs
            .iter()
            .flat_map(|run| run.glyphs.iter())
            .peekable();
        let mut x_for = |byte: usize| {
            while glyphs
                .next_if(|glyph| glyph.index < byte - line_start)
                .is_some()
            {}
            glyphs
                .peek()
                .map_or(unwrapped.width, |glyph| glyph.position.x)
        };

        for (row_end, row_end_x) in row_ends {
            while let Some(tag) = tags.get_mut(index) {
                let range = &tag.display_range;
                if range.start >= row_end {
                    break;
                }
                let start = range.start.max(row_start);
                let end = range.end.min(row_end);
                if start < end {
                    let left = bounds.left() + x_for(start) - row_start_x;
                    let right = bounds.left() + x_for(end) - row_start_x;
                    if right > left {
                        tag.rects.push(inline_tags::pill_bounds(
                            Bounds::new(point(left, row_top), size(right - left, line_height)),
                            tag.rects.is_empty(),
                            end == range.end,
                        ));
                    }
                }
                if range.end > row_end {
                    break;
                }
                index += 1;
            }
            row_start = row_end;
            row_start_x = row_end_x;
            row_top += line_height;
        }
        if index == tags.len() {
            break;
        }
        line_start = line_end + 1;
    }
    tags.retain_mut(|tag| {
        let Some(last) = tag.rects.last() else {
            return false;
        };
        tag.close_bounds = close_button_bounds(*last);
        true
    });
}

pub(super) fn close_button_bounds(rect: Bounds<Pixels>) -> Bounds<Pixels> {
    let hit = px(14.0).min(rect.size.height);
    let right_inset = px(3.0);
    let x = (rect.right() - hit - right_inset).max(rect.left());
    let y = rect.top() + (rect.size.height - hit) * 0.5;
    Bounds::new(point(x, y), size(hit, hit))
}

fn label(name: &str) -> String {
    format!("⟦{}⟧", if name.is_empty() { "…" } else { name })
}

/// Resolve ordered UTF-16 path spans in one pass over the UTF-8 source.
/// Only the verified occurrence is an attachment, not other identical text.
#[derive(Default)]
pub(crate) struct PathCursor {
    units: usize,
    byte: usize,
}

impl PathCursor {
    pub(crate) fn resolve(
        &mut self,
        text: &str,
        tag: &PathTag,
        literal: &str,
    ) -> Option<Range<usize>> {
        if literal.is_empty()
            || tag.start < self.units
            || tag.end.checked_sub(tag.start) != Some(literal.encode_utf16().count())
        {
            return None;
        }
        while self.units < tag.start {
            let ch = text[self.byte..].chars().next()?;
            self.byte += ch.len_utf8();
            self.units += ch.len_utf16();
        }
        if self.units != tag.start || !text[self.byte..].starts_with(literal) {
            return None;
        }
        let start = self.byte;
        self.byte += literal.len();
        self.units = tag.end;
        Some(start..self.byte)
    }
}

pub(super) fn project(draft: ComposerDraft) -> (String, Spans) {
    let mut text = String::new();
    let mut paths = Vec::new();
    let mut cursor = PathCursor::default();
    let mut copied = 0;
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
        let literal = if tag.source == PathSource::Pending {
            "\u{fffc}"
        } else {
            item.path.to_str().unwrap_or_default()
        };
        let Some(range) = cursor.resolve(&draft.text, tag, literal) else {
            continue;
        };
        text.push_str(&draft.text[copied..range.start]);
        copied = range.end;
        let start = text.len();
        text.push_str(&label(&item.name));
        paths.push((start..text.len(), item));
    }
    text.push_str(&draft.text[copied..]);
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
        adjust_semantic_tags(&mut self.semantic_tags, range, length);
    }

    pub(super) fn color_paths(&mut self) {
        if self.accepts_media_paste {
            // Inline path tags are painted as rounded pill cards with icons
            // in `InputElement::paint` rather than keyword-colored plain text.
            self.highlight.clear();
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

    pub(crate) fn set_semantic_tags(&mut self, tags: Vec<SemanticTag>, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| {
            if input.semantic_tags == tags {
                return;
            }
            input.semantic_tags = tags;
            if let Some(hovered) = &input.hovered_path_tag
                && matches!(
                    hovered.payload,
                    HoveredTagPayload::Command { .. } | HoveredTagPayload::Mention { .. }
                )
                && !input.semantic_tags.iter().any(|tag| tag.id == hovered.id)
            {
                input.set_hovered_path_tag(None, cx);
            }
            cx.notify();
        });
    }

    pub(crate) fn path_span_ranges(&self, cx: &App) -> Vec<Range<usize>> {
        self.input
            .read(cx)
            .path_spans
            .iter()
            .map(|(range, _)| range.clone())
            .collect()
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
                if let Some(hovered) = input.hovered_path_tag.as_mut()
                    && hovered.id == id
                {
                    (hovered.tone, hovered.icon) = attachment_style(&resolved);
                    hovered.payload = HoveredTagPayload::Attachment(resolved);
                    let next = Some(hovered.clone());
                    cx.emit(PathTagHoverEvent(next));
                }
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

    #[test]
    fn display_projection_maps_offsets_across_multiple_tags_and_unicode() {
        let make_item = |id: &str, name: &str| ComposerDraftAttachment {
            path: format!("/tmp/{name}").into(),
            mention: name.into(),
            name: name.into(),
            is_dir: false,
            is_image: name.ends_with(".png"),
            blob_reference: None,
            tag: Some(PathTag {
                id: id.into(),
                start: 0,
                end: 0,
                source: PathSource::Original,
            }),
        };
        let a = label("图.png");
        let b = label("main.rs");
        let content = format!("前{a}中{b}后");
        let a_start = "前".len();
        let a_end = a_start + a.len();
        let b_start = a_end + "中".len();
        let b_end = b_start + b.len();
        let spans = vec![
            (a_start..a_end, make_item("a", "图.png")),
            (b_start..b_end, make_item("b", "main.rs")),
        ];

        let rendered = display_text(&content, &spans, &[]);
        assert_eq!(rendered.len(), display_len(&content, &spans, &[]));
        assert!(!rendered.contains('⟦') && !rendered.contains('⟧'));
        assert!(rendered.contains("图.png") && rendered.contains("main.rs"));

        // Caret boundaries before/after each tag round-trip cleanly.
        for offset in [0, a_start, a_end, b_start, b_end, content.len()] {
            let disp = display_offset(&content, &spans, &[], offset);
            assert_eq!(content_offset(&content, &spans, &[], disp), offset);
        }
        // Offsets inside the visible filename round-trip cleanly too.
        let inner_a = a_start + OPEN_DELIM_LEN + "图".len();
        let disp_inner_a = display_offset(&content, &spans, &[], inner_a);
        assert_eq!(content_offset(&content, &spans, &[], disp_inner_a), inner_a);

        // Semantic tags (`/skill` + `@file`) project and map offsets cleanly too.
        let sem_text = "/find-skills check @src/input.rs now";
        let sem = vec![
            SemanticTag {
                range: 0..12,
                sigil_len: 1,
                id: "cmd:0:find-skills".into(),
                tone: TagTone::Skill,
                icon: "icons/sparkle.svg",
                info: SemanticTagInfo::Command {
                    name: "find-skills".into(),
                    scope: CommandScope::Skill,
                    argument_hint: None,
                    description: String::new(),
                },
            },
            SemanticTag {
                range: 19..32,
                sigil_len: 1,
                id: "mention:19:src/input.rs".into(),
                tone: TagTone::Mention,
                icon: "icons/file-types/rust.svg",
                info: SemanticTagInfo::Mention {
                    path: "src/input.rs".into(),
                    is_dir: false,
                },
            },
        ];
        let sem_rendered = display_text(sem_text, &[], &sem);
        assert_eq!(sem_rendered.len(), display_len(sem_text, &[], &sem));
        assert!(!sem_rendered.contains('/') || sem_rendered.contains("src/input.rs"));
        assert!(!sem_rendered.contains('@'));
        for offset in [0, 12, 13, 19, 32, 33, sem_text.len()] {
            let disp = display_offset(sem_text, &[], &sem, offset);
            assert_eq!(content_offset(sem_text, &[], &sem, disp), offset);
        }
        assert_eq!(removal_range(sem_text, &(0..12)), 0..13);
        assert_eq!(removal_range(sem_text, &(19..32)), 19..33);

        // The paint snapshot must preserve source indices when the two input
        // lists interleave and UTF-8 byte lengths change during projection.
        let mixed = format!("/find-skills\n{a} @src/input.rs ");
        let path_start = mixed.find('⟦').unwrap();
        let mixed_paths = vec![(path_start..path_start + a.len(), make_item("a", "图.png"))];
        let mut mixed_tags = sem;
        let mention_start = mixed.find('@').unwrap();
        mixed_tags[1].range = mention_start..mixed.len() - 1;
        let mut snapshot = Vec::new();
        let shown = project_display(&mixed, &mixed_paths, &mixed_tags, |source, range| {
            snapshot.push((source, range));
        });
        let expected = [
            (InlineTagSource::Semantic(0), "find-skills"),
            (InlineTagSource::Path(0), "图.png"),
            (InlineTagSource::Semantic(1), "src/input.rs"),
        ];
        assert_eq!(snapshot.len(), expected.len());
        for ((source, range), (expected_source, name)) in snapshot.into_iter().zip(expected) {
            assert_eq!(source, expected_source);
            assert_eq!(&shown[range], format!("{OPEN_PAD}{name}{CLOSE_PAD}"));
        }
    }
}
