//! [`BlockTree`] → GPUI elements.
//!
//! Two properties drive every decision here.
//!
//! **One shaped element per block.** A paragraph becomes a single
//! [`StyledText`] over one flat string with `TextRun`s for its inline styles —
//! not one element per line, and not an element per styled span. Layout cost
//! per block is therefore one measured-layout node and one `shape_text` call,
//! which GPUI's line-layout cache reuses verbatim across frames when the text
//! and wrap width are unchanged.
//! Math paragraphs use one measured element with retained native glyph layouts
//! and cached formula images (see [`math_text`]); ordinary prose stays on the
//! StyledText path.
//!
//! **Color is paint, geometry is layout.** Syntax highlighting, inline-code
//! washes and the selection wash are all painted from geometry read back out of
//! the text's own [`TextLayout`], so none of them can change a row's measured
//! height. That is what lets a streaming code block colorize progressively
//! without ever reflowing, and what keeps the transcript's row measurements
//! stable while a selection is dragged across it.

use super::host_image::ImageScope;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, BorderStyle, Bounds, ClipboardItem, CursorStyle, DispatchPhase, Font, FontStyle,
    FontWeight, Hsla, InteractiveText, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, Pixels, Point, SharedString, StrikethroughStyle, StyledText,
    TextLayout, TextRun, UnderlineStyle, Window, canvas, div, font, img, point, prelude::*, px,
    quad, relative, size,
};
use regex::Regex;

use crate::ui::tokens;

use super::highlight::{self, Lang, TokenClass};
use super::mend::PENDING_LINK_URL;
use super::mermaid;
use super::parser::{
    AlertKind, Block, BlockAlign, DefinitionItem, FootnoteItem, ImageItem, IncrementalParser,
    InlineRun, ListItem, TableAlign, TopBlock,
};
use super::selection::{
    RegisteredText, SelectionGranularity, SelectionRegistry, SelectionState, TextKey, line_range,
    word_range,
};
use super::veil::{RowVeil, apply_veil};
use crate::theme::Theme;
use crate::ui::menu::{ContextMenuHandle, context_menu};
use crate::ui::tooltip::Tooltip;

mod math_text;
mod prompt;
pub(crate) use prompt::{PromptTag, PromptTagEvent, PromptTagHandler};

/// Selection geometry: the laid-out text handle for one painted element.
#[derive(Clone)]
pub enum TextGeometry {
    Text(TextLayout),
    CachedText(CachedTextGeometry),
    Math(math_text::Geometry),
}

impl TextGeometry {
    fn bounds(&self) -> Bounds<Pixels> {
        match self {
            Self::Text(layout) => layout.bounds(),
            Self::CachedText(layout) => layout.bounds(),
            Self::Math(layout) => layout.bounds(),
        }
    }

    fn index_for_position(&self, position: Point<Pixels>) -> Result<usize, usize> {
        match self {
            Self::Text(layout) => layout.index_for_position(position),
            Self::CachedText(layout) => layout.index_for_position(position),
            Self::Math(layout) => layout.index_for_position(position),
        }
    }

    fn is_missing(&self) -> bool {
        match self {
            Self::Text(layout) => layout_missing(layout),
            Self::CachedText(layout) => layout.is_missing(),
            Self::Math(layout) => layout.is_missing(),
        }
    }
}

#[derive(Debug)]
struct WrappedTextBlock {
    lines: Vec<gpui::WrappedLine>,
    font_size: Pixels,
    line_height: Pixels,
    wrap_width: Option<Pixels>,
    size: gpui::Size<Pixels>,
    /// Byte offset of each hard line's start in `FlatText::text` (length `lines.len()`).
    line_starts: Vec<usize>,
    /// Cumulative y-top of each hard line (length `lines.len() + 1`) so paint
    /// binary-searches straight to the first visible line in O(log L).
    line_tops: Vec<f32>,
}

/// Cross-frame wrapped-text cache kept directly on settled [`FlatText`]s (such
/// as syntax-highlighted code blocks and plain ASCII paragraphs). Eliminates
/// per-frame `Vec<TextRun>` clones, `MacTextSystem::font_id` lookups, GPUI
/// `LineLayoutCache` lock/hash/re-insertion churn, and empty `paint_background`
/// layers.
#[derive(Debug, Default)]
pub struct WrappedTextCache {
    style: Option<(f32, f32)>,
    wrapped: Option<(f32, Rc<WrappedTextBlock>)>,
    intrinsic: Option<Rc<WrappedTextBlock>>,
}

#[derive(Clone, Default)]
pub struct CachedTextGeometry(Rc<RefCell<Option<(Bounds<Pixels>, Rc<WrappedTextBlock>)>>>);

impl CachedTextGeometry {
    fn is_missing(&self) -> bool {
        self.0.borrow().is_none()
    }

    fn bounds(&self) -> Bounds<Pixels> {
        self.0
            .borrow()
            .as_ref()
            .map_or_else(Bounds::default, |(bounds, _)| *bounds)
    }

    fn index_for_position(&self, mut position: Point<Pixels>) -> Result<usize, usize> {
        let frame = self.0.borrow();
        let Some((bounds, block)) = frame.as_ref() else {
            return Err(0);
        };
        if position.y < bounds.top() {
            return Err(0);
        }
        let line_height = block.line_height;
        let mut line_origin = bounds.origin;
        let mut line_start_ix = 0;
        for line in &block.lines {
            let line_bottom = line_origin.y + line.size(line_height).height;
            if position.y > line_bottom {
                line_origin.y = line_bottom;
                line_start_ix += line.len() + 1;
            } else {
                position.x -= line_origin.x;
                position.y -= line_origin.y;
                return match line.closest_index_for_position(position, line_height) {
                    Ok(ix) => Ok(line_start_ix + ix),
                    Err(ix) => Err(line_start_ix + ix),
                };
            }
        }
        Err(line_start_ix.saturating_sub(1))
    }

    fn range_rects(&self, range: &Range<usize>, pad_x: f32, inset_y: f32) -> Vec<Bounds<Pixels>> {
        let frame = self.0.borrow();
        let Some((bounds, block)) = frame.as_ref() else {
            return Vec::new();
        };
        if range.is_empty() || block.lines.is_empty() {
            return Vec::new();
        }
        lines_range_rects(
            block.lines.iter().map(|line| line.as_ref()),
            *bounds,
            block.line_height,
            range,
            pad_x,
            inset_y,
        )
    }
}

/// The transcript's shared selection handles, specialised to real geometry.
pub type TranscriptSelection = SelectionState<TextGeometry>;

/// An optional app-owned override for clicked markdown links.
///
/// The markdown renderer stays unaware of projects and workspace surfaces;
/// callers that do have that context can intercept a link, while every other
/// markdown view continues to use GPUI's ordinary URL opener.
pub type LinkHandler = Rc<dyn Fn(&str, &mut Window, &mut gpui::App)>;

// ── Layout metrics ─────────────────────────────────────────────────────────
//
// Everything in this block participates in measurement, so these are the only
// numbers that can change a transcript row's height.

/// Paragraph and inline metrics for one text scale.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Metrics {
    pub text_size: f32,
    pub line_height: f32,
    pub code_text_size: f32,
    pub code_line_height: f32,
    /// Vertical gap between sibling blocks.
    pub block_gap: f32,
}

impl Metrics {
    /// Assistant response scale, aligned to Antigravity's comfortable 14px / ~1.71×
    /// Latin+CJK reading rhythm.
    pub const BODY: Self = Self {
        text_size: 14.0,
        line_height: 24.0,
        code_text_size: 13.0,
        code_line_height: 20.5,
        block_gap: 12.0,
    };

    /// User-message scale, harmonized with assistant prose inside the bubble.
    pub const USER_MESSAGE: Self = Self {
        text_size: 14.0,
        line_height: 23.0,
        code_text_size: 13.0,
        code_line_height: 20.0,
        block_gap: 10.0,
    };

    /// Compact scale for reasoning, tool detail, and other secondary content.
    /// One notch under [`Metrics::BODY`], with generous line leading so long
    /// reasoning traces remain effortless to read.
    pub const COMPACT: Self = Self {
        text_size: 13.5,
        line_height: 22.0,
        code_text_size: 12.5,
        code_line_height: 19.5,
        block_gap: 10.0,
    };

    /// The UI and code font sizes the constants above were authored against.
    /// [`Metrics::scaled`] is the identity at these values, so the settings'
    /// defaults reproduce the authored transcript exactly.
    const AUTHORED_UI_FONT_SIZE: f32 = 14.0;
    const AUTHORED_CODE_FONT_SIZE: f32 = 13.0;

    /// These metrics rescaled to the user's font settings: prose follows the
    /// UI font size, code spans and blocks follow the code font size, and each
    /// surface keeps its authored proportions. Values land on half pixels so
    /// scaled text stays as crisp as the authored sizes.
    pub fn scaled(self, ui_font_size: f32, code_font_size: f32) -> Self {
        let ui = ui_font_size / Self::AUTHORED_UI_FONT_SIZE;
        let code = code_font_size / Self::AUTHORED_CODE_FONT_SIZE;
        let half = |value: f32| (value * 2.0).round() / 2.0;
        Self {
            text_size: half(self.text_size * ui),
            line_height: half(self.line_height * ui),
            code_text_size: half(self.code_text_size * code),
            code_line_height: half(self.code_line_height * code),
            block_gap: half(self.block_gap * ui),
        }
    }

    /// Document scale for a full-page reading surface: prose at the user's UI
    /// font size and code at the code font size, keeping [`Metrics::BODY`]'s
    /// proportions.
    pub fn document(text_size: f32, code_text_size: f32) -> Self {
        Self {
            text_size,
            line_height: (text_size * 1.71).round(),
            code_text_size,
            code_line_height: (code_text_size * 1.58).round(),
            block_gap: (text_size * 0.86).round(),
        }
    }
}

pub const SANS_FAMILY: &str = crate::assets::SANS_FONT_FAMILY;
/// The bundled monospace face (Google Sans Code, static weights).
pub const MONO_FAMILY: &str = crate::assets::MONO_FONT_FAMILY;

/// Inline-code pill geometry. In rich prose flow, `CODE_WASH_PAD_X` and
/// `CODE_WASH_MARGIN_X` reserve real layout width so pills never bleed into
/// adjacent CJK glyphs or punctuation.
const CODE_WASH_RADIUS: f32 = 5.0;
const CODE_WASH_PAD_X: f32 = 4.5;
const CODE_WASH_MARGIN_X: f32 = 2.0;
const CODE_WASH_INSET_Y: f32 = 2.5;
const KBD_WASH_RADIUS: f32 = 4.0;
const KBD_WASH_PAD_X: f32 = 5.5;
const KBD_WASH_MARGIN_X: f32 = 2.5;
const MARK_WASH_PAD_X: f32 = 2.5;

/// Heading scale, line height, and weight relative to body text, by level.
fn heading_metrics(level: u8, metrics: &Metrics) -> (f32, f32, FontWeight) {
    let (scale, line_ratio, weight) = match level {
        1 => (1.57, 1.32, FontWeight::BOLD),
        2 => (1.30, 1.36, FontWeight::SEMIBOLD),
        3 => (1.14, 1.40, FontWeight::SEMIBOLD),
        4 => (1.04, 1.44, FontWeight::SEMIBOLD),
        _ => (1.0, 1.50, FontWeight::SEMIBOLD),
    };
    let size = (metrics.text_size * scale).round();
    (size, (size * line_ratio).round(), weight)
}

/// Pair-aware vertical spacing between adjacent blocks so headings separate
/// clearly from preceding content while binding tightly to the content below.
fn block_gap_between(prev: &Block, next: &Block, metrics: &Metrics) -> f32 {
    let scale = metrics.text_size / Metrics::AUTHORED_UI_FONT_SIZE;
    let scaled = |px: f32| (px * scale).round();
    match (prev, next) {
        (Block::Heading { .. }, Block::Heading { .. }) => scaled(8.0),
        (_, Block::Heading { level, .. }) => match level {
            1 => scaled(24.0),
            2 => scaled(20.0),
            3 => scaled(16.0),
            4 => scaled(14.0),
            _ => scaled(12.0),
        },
        (Block::Heading { level, .. }, _) => match level {
            1 => scaled(10.0),
            2 => scaled(8.0),
            _ => scaled(6.0),
        },
        (
            Block::CodeBlock { .. }
            | Block::Table { .. }
            | Block::DisplayMath { .. }
            | Block::Mermaid { .. }
            | Block::BlockQuote { .. }
            | Block::Alert { .. }
            | Block::Details { .. }
            | Block::Footnotes { .. }
            | Block::Frontmatter { .. }
            | Block::Rule,
            _,
        )
        | (
            _,
            Block::CodeBlock { .. }
            | Block::Table { .. }
            | Block::DisplayMath { .. }
            | Block::Mermaid { .. }
            | Block::BlockQuote { .. }
            | Block::Alert { .. }
            | Block::Details { .. }
            | Block::Footnotes { .. }
            | Block::Frontmatter { .. }
            | Block::Rule,
        ) => scaled(14.0).max(metrics.block_gap),
        _ => metrics.block_gap,
    }
}

fn font_for_family(family: &str) -> Font {
    if family == MONO_FAMILY {
        crate::assets::mono_font()
    } else if family == SANS_FAMILY {
        crate::assets::sans_font()
    } else {
        let mut face = font(family);
        face.fallbacks = Some(crate::assets::text_font_fallbacks());
        face
    }
}

/// True when `text` contains CJK, fullwidth, or non-ASCII punctuation that
/// benefits from UAX #14 Kinsoku line breaking instead of GPUI's ASCII-centric
/// word wrapper.
fn needs_rich_wrapping(text: &str) -> bool {
    text.chars().any(|ch| {
        matches!(
            ch as u32,
            0x2018..=0x2027 | 0x2E80..=0x9FFF | 0xF900..=0xFAFF | 0xFE10..=0xFE6F | 0xFF00..=0xFFEF | 0x20000..=0x2FA1F
        )
    })
}

// ── Palette ────────────────────────────────────────────────────────────────

/// Colors for markdown paint, resolved once per render from the theme.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    pub text: Hsla,
    pub secondary: Hsla,
    pub tertiary: Hsla,
    pub ghost: Hsla,
    pub border: Hsla,
    pub border_strong: Hsla,
    pub inset: Hsla,
    pub overlay: Hsla,
    pub code_text: Hsla,
    pub code_wash: Hsla,
    pub code_border: Hsla,
    pub mark_wash: Hsla,
    pub link: Hsla,
    pub selection: Hsla,
    pub search_match: Hsla,
    pub active_search_match: Hsla,
    pub accent: Hsla,
    pub added: Hsla,
    pub removed: Hsla,
    is_dark: bool,
}

impl Palette {
    pub fn from_theme(theme: &Theme) -> Self {
        let search_tint = if theme.is_dark {
            gpui::hsla(0.0, 0.0, 1.0, 1.0)
        } else {
            gpui::hsla(0.0, 0.0, 0.04, 1.0)
        };
        Self {
            text: theme.text,
            secondary: theme.text_secondary,
            tertiary: theme.text_tertiary,
            ghost: theme.text_ghost,
            border: theme.border,
            border_strong: theme.border_strong,
            inset: theme.inset,
            overlay: theme.overlay,
            code_text: theme.code_text,
            code_wash: theme.code_wash,
            code_border: theme.border,
            mark_wash: if theme.is_dark {
                gpui::hsla(0.13, 0.90, 0.55, 0.24)
            } else {
                gpui::hsla(0.13, 0.95, 0.52, 0.34)
            },
            link: theme.link,
            selection: theme.selection,
            search_match: search_tint.opacity(if theme.is_dark { 0.14 } else { 0.10 }),
            active_search_match: search_tint.opacity(if theme.is_dark { 0.30 } else { 0.24 }),
            accent: theme.accent,
            added: theme.success,
            removed: theme.danger,
            is_dark: theme.is_dark,
        }
    }

    /// GitHub Alert semantic accent color, subtle fill, icon path, and label.
    pub fn alert(&self, kind: AlertKind) -> (Hsla, Hsla, &'static str, &'static str) {
        let dark = self.is_dark;
        let (accent, icon, label) = match kind {
            AlertKind::Note => (hue(dark, 0x58A6FF, 0x0969DA), "icons/info.svg", "Note"),
            AlertKind::Tip => (hue(dark, 0x3FB950, 0x1A7F37), "icons/lightbulb.svg", "Tip"),
            AlertKind::Important => (
                hue(dark, 0xA371F7, 0x8250DF),
                "icons/message-square-warning.svg",
                "Important",
            ),
            AlertKind::Warning => (hue(dark, 0xD29922, 0x9A6700), "icons/alert.svg", "Warning"),
            AlertKind::Caution => (
                hue(dark, 0xF85149, 0xCF222E),
                "icons/octagon-alert.svg",
                "Caution",
            ),
        };
        let fill = accent.opacity(if dark { 0.08 } else { 0.06 });
        (accent, fill, icon, label)
    }

    /// Antigravity-inspired calm syntax palette: balanced saturation for fast
    /// scanning in both dark and light themes without neon eye strain.
    pub fn token(&self, class: TokenClass) -> Hsla {
        let dark = self.is_dark;
        match class {
            TokenClass::Keyword => hue(dark, 0xC58AF9, 0x8430CE),
            TokenClass::Literal => hue(dark, 0xF28B82, 0xC5221F),
            TokenClass::String => hue(dark, 0x81C995, 0x137333),
            TokenClass::Comment => hue(dark, 0x8E9199, 0x6E7781),
            TokenClass::Number => hue(dark, 0xFDD663, 0xB06000),
            TokenClass::Type => hue(dark, 0x78D9EC, 0x007B83),
            TokenClass::Function => hue(dark, 0x8AB4F8, 0x1967D2),
            TokenClass::Meta => hue(dark, 0xD7AEFB, 0x9334E6),
            TokenClass::Added => hue(dark, 0x81C995, 0x137333),
            TokenClass::Removed => hue(dark, 0xF28B82, 0xC5221F),
        }
    }
}

fn hue(is_dark: bool, dark: u32, light: u32) -> Hsla {
    gpui::rgb(if is_dark { dark } else { light }).into()
}

// ── Flattened inline text ──────────────────────────────────────────────────

/// One block's inline content, ready to shape: a flat string, the `TextRun`s
/// that tile it exactly, plus the byte ranges that need paint-only decoration.
#[derive(Debug)]
pub struct FlatText {
    pub text: SharedString,
    pub runs: Vec<TextRun>,
    pub links: Vec<(Range<usize>, String)>,
    pub code_ranges: Vec<Range<usize>>,
    pub kbd_ranges: Vec<Range<usize>>,
    pub mark_ranges: Vec<Range<usize>>,
    pub sup_ranges: Vec<Range<usize>>,
    pub sub_ranges: Vec<Range<usize>>,
    pub math: Option<Rc<math_text::MathData>>,
    /// Cached rich-prose layout for blocks containing inline code, `<kbd>`,
    /// `<mark>`, `<sup>`/`<sub>`, or CJK/Kinsoku text (without math), providing
    /// scaled inline pills with real padding and UAX #14 line breaking.
    pub prose_flow: Option<Rc<math_text::MathData>>,
    /// Cross-frame wrapped-text cache for code blocks and plain ASCII prose.
    pub wrapped_cache: RefCell<WrappedTextCache>,
}

/// One literal find-in-page hit inside a shaped markdown text element.
///
/// `ordinal` is the same stable per-row element ordinal used by [`TextKey`],
/// so a search performed before an off-screen row is mounted can still point
/// at the exact range the renderer will paint after navigation reveals it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextSearchMatch {
    pub ordinal: usize,
    pub range: Range<usize>,
}

/// Paint-only search state for one markdown row. The match list is prepared
/// when the query changes; rendering only indexes the ranges for each visible
/// text element and never scans the message again on a frame.
#[derive(Clone)]
pub struct SearchHighlights {
    pub matches: Rc<Vec<TextSearchMatch>>,
    pub active: Option<TextSearchMatch>,
}

/// Flatten inline runs for shaping. Pure given the palette and base weight.
pub fn flatten(
    runs: &[InlineRun],
    palette: &Palette,
    base_weight: FontWeight,
    base_color: Hsla,
) -> FlatText {
    let mut text = String::new();
    let mut out: Vec<TextRun> = Vec::with_capacity(runs.len());
    let mut links: Vec<(Range<usize>, String)> = Vec::new();
    let mut code_ranges: Vec<Range<usize>> = Vec::new();
    let mut kbd_ranges: Vec<Range<usize>> = Vec::new();
    let mut mark_ranges: Vec<Range<usize>> = Vec::new();
    let mut sup_ranges: Vec<Range<usize>> = Vec::new();
    let mut sub_ranges: Vec<Range<usize>> = Vec::new();
    let mut math = Vec::new();
    let mut tags = Vec::new();

    let push_merged =
        |ranges: &mut Vec<Range<usize>>, start: usize, end: usize| match ranges.last_mut() {
            Some(range) if range.end == start => range.end = end,
            _ => ranges.push(start..end),
        };

    for run in runs {
        if run.text.is_empty() {
            continue;
        }
        let start = text.len();
        text.push_str(&run.text);
        let end = text.len();
        if let Some(tag) = &run.style.prompt_tag {
            tags.push(math_text::TagSpan {
                range: start..end,
                tag: tag.clone(),
                run: out.len(),
            });
        }
        if run.style.math {
            math.push(math_text::MathSpan {
                range: start..end,
                latex: std::sync::Arc::from(run.text.as_str()),
                display: false,
            });
        }

        let mut run_font = if run.style.code || run.style.kbd {
            crate::assets::mono_font()
        } else {
            crate::assets::sans_font()
        };
        run_font.weight = if run.style.bold && base_weight < FontWeight::SEMIBOLD {
            FontWeight::SEMIBOLD
        } else if (run.style.kbd || run.style.footnote_ref.is_some())
            && base_weight < FontWeight::MEDIUM
        {
            FontWeight::MEDIUM
        } else {
            base_weight
        };
        run_font.style = if run.style.italic {
            FontStyle::Italic
        } else {
            FontStyle::Normal
        };

        if run.style.code {
            push_merged(&mut code_ranges, start, end);
        } else if run.style.kbd {
            push_merged(&mut kbd_ranges, start, end);
        }
        if run.style.mark {
            push_merged(&mut mark_ranges, start, end);
        }
        if run.style.superscript || run.style.footnote_ref.is_some() {
            push_merged(&mut sup_ranges, start, end);
        } else if run.style.subscript {
            push_merged(&mut sub_ranges, start, end);
        }
        if let Some(url) = &run.style.link {
            // A still-streaming link keeps link styling — so the URL settling
            // changes nothing visually — but must not become clickable.
            if url != PENDING_LINK_URL {
                match links.last_mut() {
                    Some((range, last)) if range.end == start && last == url => range.end = end,
                    _ => links.push((start..end, url.clone())),
                }
            }
        }

        let is_link = run.style.link.is_some();
        let is_footnote_ref = run.style.footnote_ref.is_some();
        let underline = if is_link {
            Some(UnderlineStyle {
                color: Some(palette.link.opacity(0.45)),
                thickness: px(1.0),
                wavy: false,
            })
        } else if run.style.underline {
            Some(UnderlineStyle {
                color: Some(base_color.opacity(0.75)),
                thickness: px(1.0),
                wavy: false,
            })
        } else {
            None
        };
        out.push(TextRun {
            len: run.text.len(),
            font: run_font,
            color: if let Some(tag) = &run.style.prompt_tag {
                let theme = if palette.is_dark {
                    Theme::dark()
                } else {
                    Theme::light()
                };
                theme.tag_palette(tag.tone).text
            } else if is_link || is_footnote_ref {
                palette.link
            } else if run.style.code {
                palette.code_text
            } else {
                base_color
            },
            // Inline code, `<kbd>`, and `<mark>` washes are painted as rounded
            // quads by the rich-prose flow; a run background could only ever be
            // a square box.
            background_color: None,
            underline,
            strikethrough: run.style.strikethrough.then_some(StrikethroughStyle {
                thickness: px(1.0),
                color: Some(palette.tertiary),
            }),
        });
    }

    let has_math = !math.is_empty();
    let use_prose_flow = !tags.is_empty()
        || !has_math
            && (!code_ranges.is_empty()
                || !kbd_ranges.is_empty()
                || !mark_ranges.is_empty()
                || !sup_ranges.is_empty()
                || !sub_ranges.is_empty()
                || needs_rich_wrapping(&text));
    FlatText {
        text: text.into(),
        runs: out,
        links,
        code_ranges,
        kbd_ranges,
        mark_ranges,
        sup_ranges,
        sub_ranges,
        math: has_math.then(|| Rc::new(math_text::MathData::new(math))),
        prose_flow: use_prose_flow.then(|| Rc::new(math_text::MathData::prose(tags))),
        wrapped_cache: RefCell::new(WrappedTextCache::default()),
    }
}

/// A flat string with uniform styling, for non-markdown transcript text.
pub fn flatten_plain(
    text: impl Into<SharedString>,
    family: &'static str,
    weight: FontWeight,
    color: Hsla,
) -> FlatText {
    let text: SharedString = text.into();
    let mut run_font = font_for_family(family);
    run_font.weight = weight;
    let runs = if text.is_empty() {
        Vec::new()
    } else {
        vec![TextRun {
            len: text.len(),
            font: run_font,
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        }]
    };
    FlatText {
        text,
        runs,
        links: Vec::new(),
        code_ranges: Vec::new(),
        kbd_ranges: Vec::new(),
        mark_ranges: Vec::new(),
        sup_ranges: Vec::new(),
        sub_ranges: Vec::new(),
        math: None,
        prose_flow: None,
        wrapped_cache: RefCell::new(WrappedTextCache::default()),
    }
}

/// Top-level block count above which a [`MarkdownView`] switches to
/// viewport-virtualized block mounting (`MarkdownBlocks`) so both settled and
/// live-streaming long replies stay O(visible blocks).
const VIRTUALIZE_BLOCK_THRESHOLD: usize = 10;
/// Body row count above which a Markdown table switches to viewport-virtualized
/// row mounting (`VirtualizedTable`) so 200+ row tables stay O(visible rows).
const VIRTUALIZE_TABLE_ROW_THRESHOLD: usize = 24;
const VIRTUALIZE_OVERSCAN_PX: f32 = 160.0;

#[derive(Default)]
struct BlockLayoutCache {
    key: Option<(f32, bool, Palette, Metrics)>,
    heights: Vec<f32>,
    margins: Vec<f32>,
    prefix_y: Vec<f32>,
    total_height: f32,
}

impl BlockLayoutCache {
    fn clear(&mut self) {
        self.key = None;
        self.heights.clear();
        self.margins.clear();
        self.prefix_y.clear();
        self.total_height = 0.0;
    }

    /// Keep cached heights for settled prefix blocks `0..settled_len` across
    /// streaming appends so only the trailing 1–2 volatile blocks re-measure.
    fn invalidate_from(&mut self, settled_len: usize) {
        if settled_len == 0 {
            self.clear();
            return;
        }
        if settled_len < self.heights.len() {
            self.heights.truncate(settled_len);
            self.margins.truncate(settled_len);
            self.recompute_prefix();
        }
    }

    fn recompute_prefix(&mut self) {
        self.prefix_y.clear();
        self.prefix_y.reserve(self.heights.len());
        let mut y = 0.0f32;
        for (&margin, &height) in self.margins.iter().zip(self.heights.iter()) {
            y += margin;
            self.prefix_y.push(y);
            y += height;
        }
        self.total_height = y;
    }
}

#[derive(Default)]
struct TableLayoutCache {
    key: Option<(f32, bool, Palette, Metrics, usize)>,
    heights: Vec<f32>,
    prefix_y: Vec<f32>,
    total_height: f32,
}

impl TableLayoutCache {
    fn recompute_prefix(&mut self) {
        self.prefix_y.clear();
        self.prefix_y.reserve(self.heights.len());
        let mut y = 0.0f32;
        for &height in &self.heights {
            self.prefix_y.push(y);
            y += height;
        }
        self.total_height = y;
    }
}

// ── Per-message state ──────────────────────────────────────────────────────

/// Everything the renderer keeps between frames for one markdown body.
///
/// The flatten cache is keyed by element ordinal and pruned only back to the
/// parser's stable prefix, so a streamed delta rebuilds the final block's
/// elements and reuses every settled one.
pub struct MarkdownView {
    prompt: Option<Box<prompt::PromptCache>>,
    parser: IncrementalParser,
    /// Mended replacement for the final block while streaming.
    tail: Vec<TopBlock>,
    flats: Rc<RefCell<HashMap<usize, Rc<FlatText>>>>,
    /// Per-table row-height caches keyed by table ordinal for huge tables.
    table_layouts: Rc<RefCell<HashMap<usize, Rc<RefCell<TableLayoutCache>>>>>,
    /// Lazily materialized display blocks shared with [`MarkdownBlocks`] for
    /// O(visible blocks) virtualization of long documents.
    display_blocks: RefCell<Option<Rc<Vec<Block>>>>,
    /// Cached per-block heights and prefix y-offsets for long documents.
    block_layout: Rc<RefCell<BlockLayoutCache>>,
    /// First element ordinal belonging to the final block — the only block an
    /// append can change. Recorded during render, because only the renderer
    /// knows how many text elements each block expands into.
    volatile_from: Cell<usize>,
    /// Style the cached flats were built for. Colors live inside `TextRun`s, so
    /// a theme switch has to drop them or the transcript keeps painting the old
    /// palette.
    style: Cell<Option<(Palette, Metrics)>>,
    /// Per-element opacity spans for the live response. Text is committed to
    /// layout immediately; only these paint colors animate.
    veil: Rc<RefCell<RowVeil>>,
    /// Code-block ordinals currently showing successful copy feedback. Kept
    /// outside the parsed/flattened caches so a three-second icon change never
    /// invalidates text shaping.
    copied_code_blocks: Rc<RefCell<HashMap<usize, u64>>>,
    /// User-toggled `<details>` open/closed state keyed by details ordinal.
    details_open: Rc<RefCell<HashMap<usize, bool>>>,
    /// User-toggled Mermaid raw-source view keyed by mermaid block ordinal.
    mermaid_show_code: Rc<RefCell<HashMap<usize, bool>>>,
    streaming: Cell<bool>,
}

impl Default for MarkdownView {
    fn default() -> Self {
        Self::new()
    }
}

impl MarkdownView {
    pub fn new() -> Self {
        Self {
            parser: IncrementalParser::new(),
            prompt: None,
            tail: Vec::new(),
            flats: Rc::new(RefCell::new(HashMap::new())),
            table_layouts: Rc::new(RefCell::new(HashMap::new())),
            display_blocks: RefCell::new(None),
            block_layout: Rc::new(RefCell::new(BlockLayoutCache::default())),
            volatile_from: Cell::new(0),
            style: Cell::new(None),
            veil: Rc::new(RefCell::new(RowVeil::default())),
            copied_code_blocks: Rc::new(RefCell::new(HashMap::new())),
            details_open: Rc::new(RefCell::new(HashMap::new())),
            mermaid_show_code: Rc::new(RefCell::new(HashMap::new())),
            streaming: Cell::new(false),
        }
    }

    /// Document-reading view that folds single soft line breaks inside
    /// paragraphs like standard CommonMark (for READMEs and markdown files).
    pub fn document() -> Self {
        Self {
            parser: IncrementalParser::document(),
            ..Self::new()
        }
    }

    /// A view attached to an already-streaming body. Its first rendered text
    /// becomes the full-opacity baseline; later appends fade normally.
    pub fn seeded() -> Self {
        let view = Self::new();
        *view.veil.borrow_mut() = RowVeil::seeded();
        view
    }

    /// Reattach an existing parsed view without animating text that arrived
    /// while its session was off screen.
    pub fn seed_streaming_baseline(&self) {
        *self.veil.borrow_mut() = RowVeil::seeded();
    }

    /// Point the view at `text`. `mend` closes hanging inline markers, which is
    /// wanted while a response streams and not once it has settled.
    /// Bytes of source this view retains. Parsed structures run to roughly
    /// seventeen times this, so it is the honest unit for bounding a cache.
    pub fn source_len(&self) -> usize {
        self.parser.text().len()
    }

    pub fn set_text(&mut self, text: &str, mend: bool) {
        // An authoritative replacement can reuse a row id. Never carry
        // prompt-only decorations over to a different kind of message.
        if self.prompt.take().is_some() {
            *self = Self::new();
        }
        let was_streaming = self.streaming.replace(mend);
        if !mend && was_streaming {
            *self.veil.borrow_mut() = RowVeil::default();
        } else if mend && !was_streaming && !self.parser.text().is_empty() {
            // A completed body that starts streaming again already has a
            // rendered baseline. Do not make that history dissolve again.
            *self.veil.borrow_mut() = RowVeil::seeded();
        }
        let changed = self.parser.text() != text;
        let append = !changed || text.starts_with(self.parser.text());
        let prev_settled_blocks = self.parser.display_tail_start();
        if changed {
            self.parser.set_text(text);
        }
        // The mended display tail depends only on the source and the
        // streaming flag. Deriving it re-mends — and, with a hanging marker,
        // re-parses — the final block, and `set_text` runs for every visible
        // row on every frame, so a frame that changed neither input must not
        // pay for it.
        if changed || mend != was_streaming {
            let tail = if mend {
                self.parser.display_tail().unwrap_or_default()
            } else {
                Vec::new()
            };
            if changed || tail != self.tail {
                self.tail = tail;
                *self.display_blocks.borrow_mut() = None;
                // Preserve cached block heights for the settled prefix across
                // streaming appends so a 100-block live response only measures
                // its trailing 1–2 blocks.
                let settled_blocks = if append {
                    prev_settled_blocks.min(self.parser.display_tail_start())
                } else {
                    0
                };
                self.block_layout
                    .borrow_mut()
                    .invalidate_from(settled_blocks);
                // Markdown block structure only ever extends the final block,
                // so every element before it is still valid. A streamed delta
                // thus re-flattens one block instead of the whole response.
                let boundary = if append { self.volatile_from.get() } else { 0 };
                self.flats
                    .borrow_mut()
                    .retain(|ordinal, _| *ordinal < boundary);
                self.table_layouts
                    .borrow_mut()
                    .retain(|ordinal, _| *ordinal < boundary);
            }
        }
    }

    pub fn is_fading(&self) -> bool {
        self.streaming.get() && self.veil.borrow().is_fading()
    }

    /// Drop cached flats if the style they were built for no longer applies.
    fn sync_style(&self, palette: &Palette, metrics: &Metrics) {
        let current = (*palette, *metrics);
        if self.style.get() != Some(current) {
            self.style.set(Some(current));
            self.flats.borrow_mut().clear();
            self.table_layouts.borrow_mut().clear();
            self.block_layout.borrow_mut().clear();
        }
    }

    /// Cached owned snapshot of display blocks for block virtualization.
    fn display_blocks_snapshot(&self) -> Rc<Vec<Block>> {
        if let Some(cached) = self.display_blocks.borrow().as_ref() {
            return cached.clone();
        }
        let snapshot = Rc::new(self.blocks().cloned().collect::<Vec<_>>());
        *self.display_blocks.borrow_mut() = Some(snapshot.clone());
        snapshot
    }

    /// Flattened inline content for the element at `ordinal`, built on miss.
    #[cfg(test)]
    fn flat(&self, ordinal: usize, build: impl FnOnce() -> FlatText) -> Rc<FlatText> {
        RenderCache::from_view(self).flat(ordinal, build)
    }

    /// Display blocks in document order: the settled prefix, then the mended
    /// tail when one is active.
    fn blocks(&self) -> impl Iterator<Item = &Block> + '_ {
        let all = &self.parser.tree().blocks;
        let settled = if self.tail.is_empty() {
            all.len()
        } else {
            self.parser.display_tail_start()
        };
        all[..settled]
            .iter()
            .chain(self.tail.iter())
            .map(|top| &top.block)
    }
}

/// Shared cross-frame caches consulted during a render pass.
#[derive(Clone, Copy)]
struct RenderCache<'a> {
    flats: &'a Rc<RefCell<HashMap<usize, Rc<FlatText>>>>,
    table_layouts: &'a Rc<RefCell<HashMap<usize, Rc<RefCell<TableLayoutCache>>>>>,
    copied_code_blocks: &'a Rc<RefCell<HashMap<usize, u64>>>,
    details_open: &'a Rc<RefCell<HashMap<usize, bool>>>,
    mermaid_show_code: &'a Rc<RefCell<HashMap<usize, bool>>>,
    block_layout: &'a Rc<RefCell<BlockLayoutCache>>,
    veil: Option<&'a RefCell<RowVeil>>,
    streaming: bool,
    volatile_from: usize,
}

impl<'a> RenderCache<'a> {
    fn from_view(view: &'a MarkdownView) -> Self {
        Self {
            flats: &view.flats,
            table_layouts: &view.table_layouts,
            copied_code_blocks: &view.copied_code_blocks,
            details_open: &view.details_open,
            mermaid_show_code: &view.mermaid_show_code,
            block_layout: &view.block_layout,
            veil: Some(view.veil.as_ref()),
            streaming: view.streaming.get(),
            volatile_from: block_ordinal_base(view.parser.display_tail_start()),
        }
    }

    fn flat(&self, ordinal: usize, build: impl FnOnce() -> FlatText) -> Rc<FlatText> {
        self.flats
            .borrow_mut()
            .entry(ordinal)
            .or_insert_with(|| Rc::new(build()))
            .clone()
    }

    fn table_layout(&self, ordinal: usize) -> Rc<RefCell<TableLayoutCache>> {
        self.table_layouts
            .borrow_mut()
            .entry(ordinal)
            .or_default()
            .clone()
    }
}

// ── Render context ─────────────────────────────────────────────────────────

/// Everything a render pass needs, plus the element counter that assigns
/// document-ordered keys. Keys stay stable frame to frame as long as the block
/// structure does, which is what lets a selection survive scrolling.
pub struct Ctx<'a> {
    row: Rc<str>,
    palette: &'a Palette,
    text_color: Hsla,
    list_depth: usize,
    metrics: Metrics,
    selection: TranscriptSelection,
    search: Option<SearchHighlights>,
    link_handler: Option<LinkHandler>,
    prompt_tag_handler: Option<PromptTagHandler>,
    /// Host connection, root and optional Markdown source directory.
    image_scope: Option<ImageScope>,
    /// Cross-frame flatten cache, when this render has one to consult.
    cache: Option<RenderCache<'a>>,
    next_ordinal: Cell<usize>,
    /// Set while rendering the first element of a block, for copy spacing.
    starts_block: Cell<bool>,
    animate_streaming: bool,
    math_enabled: bool,
    math_menu: Option<ContextMenuHandle>,
    wrap_math_menu: bool,
    now: Instant,
}

impl<'a> Ctx<'a> {
    pub fn new(
        row: impl Into<Rc<str>>,
        palette: &'a Palette,
        metrics: Metrics,
        selection: TranscriptSelection,
    ) -> Self {
        Self {
            row: row.into(),
            palette,
            text_color: palette.text,
            list_depth: 0,
            metrics,
            selection,
            search: None,
            link_handler: None,
            prompt_tag_handler: None,
            image_scope: None,
            cache: None,
            next_ordinal: Cell::new(0),
            starts_block: Cell::new(true),
            animate_streaming: true,
            math_enabled: true,
            math_menu: None,
            wrap_math_menu: false,
            now: Instant::now(),
        }
    }

    pub fn selection(&self) -> &TranscriptSelection {
        &self.selection
    }

    pub fn with_link_handler(mut self, handler: LinkHandler) -> Self {
        self.link_handler = Some(handler);
        self
    }

    pub(crate) fn with_prompt_tags(mut self, handler: PromptTagHandler) -> Self {
        self.prompt_tag_handler = Some(handler);
        self
    }

    pub fn with_image_scope(mut self, image_scope: ImageScope) -> Self {
        self.image_scope = Some(image_scope);
        self
    }

    pub fn with_search_highlights(mut self, highlights: SearchHighlights) -> Self {
        self.search = Some(highlights);
        self
    }

    pub fn with_streaming_animation(mut self, animate: bool) -> Self {
        self.animate_streaming = animate;
        self
    }

    pub fn with_math_enabled(mut self, enabled: bool) -> Self {
        self.math_enabled = enabled;
        self
    }

    /// Contribute formula actions to an existing message menu.
    pub fn with_context_menu(mut self, menu: ContextMenuHandle) -> Self {
        self.math_menu = Some(menu);
        self.wrap_math_menu = false;
        self
    }

    /// Give a standalone Markdown surface its own formula context menu.
    pub fn with_math_context_menu(mut self, menu: ContextMenuHandle) -> Self {
        self.math_menu = Some(menu);
        self.wrap_math_menu = true;
        self
    }

    fn with_cache(&self, view: &'a MarkdownView) -> Self {
        Self {
            row: self.row.clone(),
            palette: self.palette,
            text_color: self.text_color,
            list_depth: self.list_depth,
            metrics: self.metrics,
            selection: self.selection.clone(),
            search: self.search.clone(),
            link_handler: self.link_handler.clone(),
            prompt_tag_handler: self.prompt_tag_handler.clone(),
            image_scope: self.image_scope.clone(),
            cache: Some(RenderCache::from_view(view)),
            next_ordinal: Cell::new(self.next_ordinal.get()),
            starts_block: Cell::new(self.starts_block.get()),
            animate_streaming: self.animate_streaming,
            math_enabled: self.math_enabled,
            math_menu: self.math_menu.clone(),
            wrap_math_menu: self.wrap_math_menu,
            now: Instant::now(),
        }
    }

    fn with_text_color(&self, text_color: Hsla) -> Self {
        Self {
            row: self.row.clone(),
            palette: self.palette,
            text_color,
            list_depth: self.list_depth,
            metrics: self.metrics,
            selection: self.selection.clone(),
            search: self.search.clone(),
            link_handler: self.link_handler.clone(),
            prompt_tag_handler: self.prompt_tag_handler.clone(),
            image_scope: self.image_scope.clone(),
            cache: self.cache,
            next_ordinal: Cell::new(self.next_ordinal.get()),
            starts_block: Cell::new(self.starts_block.get()),
            animate_streaming: self.animate_streaming,
            math_enabled: self.math_enabled,
            math_menu: self.math_menu.clone(),
            wrap_math_menu: self.wrap_math_menu,
            now: self.now,
        }
    }

    fn with_nested_list(&self) -> Self {
        Self {
            row: self.row.clone(),
            palette: self.palette,
            text_color: self.text_color,
            list_depth: self.list_depth + 1,
            metrics: self.metrics,
            selection: self.selection.clone(),
            search: self.search.clone(),
            link_handler: self.link_handler.clone(),
            prompt_tag_handler: self.prompt_tag_handler.clone(),
            image_scope: self.image_scope.clone(),
            cache: self.cache,
            next_ordinal: Cell::new(self.next_ordinal.get()),
            starts_block: Cell::new(self.starts_block.get()),
            animate_streaming: self.animate_streaming,
            math_enabled: self.math_enabled,
            math_menu: self.math_menu.clone(),
            wrap_math_menu: self.wrap_math_menu,
            now: self.now,
        }
    }

    fn with_metrics(&self, metrics: Metrics) -> Self {
        Self {
            row: self.row.clone(),
            palette: self.palette,
            text_color: self.text_color,
            list_depth: self.list_depth,
            metrics,
            selection: self.selection.clone(),
            search: self.search.clone(),
            link_handler: self.link_handler.clone(),
            prompt_tag_handler: self.prompt_tag_handler.clone(),
            image_scope: self.image_scope.clone(),
            cache: self.cache,
            next_ordinal: Cell::new(self.next_ordinal.get()),
            starts_block: Cell::new(self.starts_block.get()),
            animate_streaming: self.animate_streaming,
            math_enabled: self.math_enabled,
            math_menu: self.math_menu.clone(),
            wrap_math_menu: self.wrap_math_menu,
            now: self.now,
        }
    }

    fn sync_child_state(&self, child: &Self) {
        self.next_ordinal.set(child.next_ordinal.get());
        self.starts_block.set(child.starts_block.get());
    }

    fn next_key(&self) -> TextKey {
        let ordinal = self.next_ordinal.get();
        self.next_ordinal.set(ordinal + 1);
        TextKey::new(self.row.clone(), ordinal)
    }

    fn take_block_break(&self) -> bool {
        self.starts_block.replace(false)
    }

    /// Flatten through the cache when one is wired: a settled block reuses its
    /// string and `TextRun`s untouched, so an unchanged paragraph costs one
    /// `Rc` clone per frame instead of a fresh allocation.
    fn flat(&self, ordinal: usize, build: impl FnOnce() -> FlatText) -> Rc<FlatText> {
        match self.cache {
            Some(cache) => cache.flat(ordinal, build),
            None => Rc::new(build()),
        }
    }
}

// ── The shared text primitive ──────────────────────────────────────────────

/// Zero-layout-node wrapper that skips painting off-screen text elements
/// (such as code blocks scrolled out of the viewport inside a long message or
/// markdown preview) while keeping `request_layout` and `prepaint` intact so
/// selection geometry and find-in-page bounds stay exact.
struct ViewportCulled(AnyElement);

impl gpui::Element for ViewportCulled {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<gpui::ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut gpui::App,
    ) -> (gpui::LayoutId, Self::RequestLayoutState) {
        (self.0.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut gpui::App,
    ) {
        self.0.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        _: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut gpui::App,
    ) {
        if bounds.intersects(&window.content_mask().bounds) {
            self.0.paint(window, cx);
        }
    }
}

/// One selectable, decorated text element.
///
/// The `canvas` underlay is an *earlier sibling* than the text, so GPUI paints
/// it first — underneath the glyphs — while the text's prepaint has already
/// filled in the shared [`TextLayout`]. That ordering is what lets a pure-paint
/// pass read real glyph geometry without a second layout pass.
fn text_element_with_selection(
    flat: &FlatText,
    runs: Vec<TextRun>,
    key: TextKey,
    selection: TranscriptSelection,
    search: Option<SearchHighlights>,
    link_handler: Option<LinkHandler>,
    code_wash: Hsla,
    selection_wash: Hsla,
    search_match_wash: Hsla,
    active_search_match_wash: Hsla,
    block_break: bool,
) -> AnyElement {
    let styled = StyledText::new(flat.text.clone()).with_runs(runs);
    let layout = styled.layout().clone();

    let body: AnyElement = if flat.links.is_empty() {
        ViewportCulled(styled.into_any_element()).into_any_element()
    } else {
        let (ranges, urls): (Vec<_>, Vec<_>) = flat.links.iter().cloned().unzip();
        let id = SharedString::from(format!("{}-t{}", key.row, key.index));
        ViewportCulled(
            InteractiveText::new(id, styled)
                .on_click(ranges, move |clicked, window, cx| {
                    if let Some(url) = urls.get(clicked) {
                        if let Some(handler) = &link_handler {
                            handler(url, window, cx);
                        } else if crate::md::host::external(url) {
                            cx.open_url(url);
                        }
                    }
                })
                .into_any_element(),
        )
        .into_any_element()
    };

    let underlay = canvas(|_, _, _| (), {
        let text = flat.text.clone();
        let code_ranges = flat.code_ranges.clone();
        let layout = layout.clone();
        let key = key.clone();
        move |bounds, _, window, _| {
            // Paint order is document order, so always appending here
            // preserves selection continuity even when a block scrolls away.
            selection.registry.borrow_mut().push(RegisteredText {
                key: key.clone(),
                text: Rc::from(text.as_ref()),
                block_break,
                geometry: TextGeometry::Text(layout.clone()),
            });
            let clip = window.content_mask().bounds;
            if !bounds.intersects(&clip) {
                return;
            }
            for range in &code_ranges {
                for rect in range_rects(&layout, range, CODE_WASH_PAD_X, CODE_WASH_INSET_Y) {
                    if rect.intersects(&clip) {
                        window.paint_quad(quad(
                            rect,
                            px(CODE_WASH_RADIUS),
                            code_wash,
                            px(0.0),
                            gpui::transparent_black(),
                            BorderStyle::default(),
                        ));
                    }
                }
            }
            if let Some(search) = &search {
                let first = search
                    .matches
                    .partition_point(|found| found.ordinal < key.index);
                for found in search.matches[first..]
                    .iter()
                    .take_while(|found| found.ordinal == key.index)
                {
                    let color = if search.active.as_ref() == Some(found) {
                        active_search_match_wash
                    } else {
                        search_match_wash
                    };
                    for rect in range_rects(&layout, &found.range, 1.0, 1.0) {
                        if rect.intersects(&clip) {
                            window.paint_quad(quad(
                                rect,
                                px(2.0),
                                color,
                                px(0.0),
                                gpui::transparent_black(),
                                BorderStyle::default(),
                            ));
                        }
                    }
                }
            }
            if let Some(range) = selection.selection.borrow().wash_range(&key) {
                for rect in range_rects(&layout, &range, 0.0, 0.0) {
                    if rect.intersects(&clip) {
                        window.paint_quad(quad(
                            rect,
                            px(0.0),
                            selection_wash,
                            px(0.0),
                            gpui::transparent_black(),
                            BorderStyle::default(),
                        ));
                    }
                }
            }
        }
    })
    .absolute()
    .size_full();

    div()
        .relative()
        .w_full()
        .min_w_0()
        .cursor(CursorStyle::IBeam)
        .child(underlay)
        .child(body)
        .into_any_element()
}

/// Single-element wrapped text backed by [`FlatText::wrapped_cache`].
///
/// Used for settled code blocks and plain ASCII paragraphs without links or
/// active streaming veils: skips per-frame `Vec<TextRun>` clones, GPUI
/// `LineLayoutCache` lock/hash churn, and empty `paint_background` layers, and
/// binary-searches `line_tops` to paint only hard lines inside the viewport.
struct CachedWrappedText {
    flat: Rc<FlatText>,
    key: TextKey,
    geometry: CachedTextGeometry,
    selection: TranscriptSelection,
    search: Option<SearchHighlights>,
    palette: Palette,
    block_break: bool,
    veil_spans: Vec<super::veil::VeilSpan>,
}

fn slice_text_runs(runs: &[TextRun], range: Range<usize>) -> Vec<TextRun> {
    let mut start = 0;
    runs.iter()
        .filter_map(|run| {
            let end = start + run.len;
            let len = end.min(range.end).saturating_sub(start.max(range.start));
            start = end;
            (len > 0).then(|| TextRun { len, ..run.clone() })
        })
        .collect()
}

fn local_line_veil_spans(
    veil_spans: &[super::veil::VeilSpan],
    range: &Range<usize>,
) -> Vec<super::veil::VeilSpan> {
    let mut out = Vec::new();
    for (span, opacity) in veil_spans {
        if *opacity >= 1.0 {
            continue;
        }
        let start = span.start.max(range.start);
        let end = span.end.min(range.end);
        if start < end {
            out.push(((start - range.start)..(end - range.start), *opacity));
        }
    }
    out
}

impl gpui::Element for CachedWrappedText {
    type RequestLayoutState = gpui::TextAlign;
    type PrepaintState = ();

    fn id(&self) -> Option<gpui::ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        _: &mut gpui::App,
    ) -> (gpui::LayoutId, Self::RequestLayoutState) {
        let style = window.text_style();
        let font_size = f32::from(style.font_size.to_pixels(window.rem_size()));
        let line_height = f32::from(
            style
                .line_height
                .to_pixels(px(font_size).into(), window.rem_size()),
        );
        let align = style.text_align;
        let flat = self.flat.clone();
        let geometry = self.geometry.clone();
        let layout_id = window.request_measured_layout(
            Default::default(),
            move |known, available, window, _| {
                let wrap_width = known
                    .width
                    .or(match available.width {
                        gpui::AvailableSpace::Definite(width) => Some(width),
                        _ => None,
                    })
                    .map(|width| width.max(px(1.0)));
                let mut cache = flat.wrapped_cache.borrow_mut();
                if cache.style != Some((font_size, line_height)) {
                    cache.style = Some((font_size, line_height));
                    cache.wrapped = None;
                    cache.intrinsic = None;
                }
                let build_block = |wrap: Option<Pixels>, window: &mut Window| {
                    let lines = window
                        .text_system()
                        .shape_text(flat.text.clone(), px(font_size), &flat.runs, wrap, None)
                        .map(|lines| lines.into_vec())
                        .unwrap_or_default();
                    let lh = px(line_height);
                    let mut total_size: gpui::Size<Pixels> = gpui::Size::default();
                    let mut line_starts = Vec::with_capacity(lines.len());
                    let mut line_tops = Vec::with_capacity(lines.len() + 1);
                    let mut byte_cursor = 0usize;
                    let mut y = 0.0f32;
                    for line in &lines {
                        line_starts.push(byte_cursor);
                        line_tops.push(y);
                        let line_size = line.size(lh);
                        y += f32::from(line_size.height);
                        total_size.height += line_size.height;
                        total_size.width = total_size.width.max(line_size.width).ceil();
                        byte_cursor += line.len() + 1;
                    }
                    line_tops.push(y);
                    Rc::new(WrappedTextBlock {
                        lines,
                        font_size: px(font_size),
                        line_height: lh,
                        wrap_width: wrap,
                        size: total_size,
                        line_starts,
                        line_tops,
                    })
                };
                let block = match wrap_width {
                    None => cache
                        .intrinsic
                        .get_or_insert_with(|| build_block(None, window))
                        .clone(),
                    Some(wrap) => {
                        let wrap_f = f32::from(wrap);
                        if cache
                            .wrapped
                            .as_ref()
                            .is_none_or(|(prev_w, _)| *prev_w != wrap_f)
                        {
                            let built = build_block(Some(wrap), window);
                            cache.wrapped = Some((wrap_f, built));
                        }
                        cache.wrapped.as_ref().unwrap().1.clone()
                    }
                };
                let size = block.size;
                *geometry.0.borrow_mut() =
                    Some((Bounds::new(point(px(0.0), px(0.0)), size), block));
                size
            },
        );
        (layout_id, align)
    }

    fn prepaint(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        _: &mut Window,
        _: &mut gpui::App,
    ) {
        if let Some((stored, _)) = self.geometry.0.borrow_mut().as_mut() {
            *stored = bounds;
        }
    }

    fn paint(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        align: &mut Self::RequestLayoutState,
        _: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut gpui::App,
    ) {
        self.selection.registry.borrow_mut().push(RegisteredText {
            key: self.key.clone(),
            text: Rc::from(self.flat.text.as_ref()),
            block_break: self.block_break,
            geometry: TextGeometry::CachedText(self.geometry.clone()),
        });

        let clip = window.content_mask().bounds;
        if !bounds.intersects(&clip) {
            return;
        }

        if let Some(search) = &self.search {
            let first = search
                .matches
                .partition_point(|found| found.ordinal < self.key.index);
            for found in search.matches[first..]
                .iter()
                .take_while(|found| found.ordinal == self.key.index)
            {
                let color = if search.active.as_ref() == Some(found) {
                    self.palette.active_search_match
                } else {
                    self.palette.search_match
                };
                for rect in self.geometry.range_rects(&found.range, 1.0, 1.0) {
                    if rect.intersects(&clip) {
                        window.paint_quad(quad(
                            rect,
                            px(2.0),
                            color,
                            px(0.0),
                            gpui::transparent_black(),
                            BorderStyle::default(),
                        ));
                    }
                }
            }
        }
        if let Some(range) = self.selection.selection.borrow().wash_range(&self.key) {
            for rect in self.geometry.range_rects(&range, 0.0, 0.0) {
                if rect.intersects(&clip) {
                    window.paint_quad(quad(
                        rect,
                        px(0.0),
                        self.palette.selection,
                        px(0.0),
                        gpui::transparent_black(),
                        BorderStyle::default(),
                    ));
                }
            }
        }

        if let Some((_, block)) = self.geometry.0.borrow().as_ref()
            && !block.lines.is_empty()
        {
            let local_clip_top = f32::from(clip.top() - bounds.origin.y);
            let local_clip_bottom = f32::from(clip.bottom() - bounds.origin.y);
            // Binary-search directly to the first hard line whose bottom edge
            // reaches `local_clip_top` (line `i`'s bottom is `line_tops[i + 1]`).
            let first_visible =
                block.line_tops[1..].partition_point(|&bottom| bottom < local_clip_top);
            let has_veil = !self.veil_spans.is_empty();
            for line_ix in first_visible..block.lines.len() {
                let top = block.line_tops[line_ix];
                if top > local_clip_bottom {
                    break;
                }
                let origin = point(bounds.origin.x, bounds.origin.y + px(top));
                let line = &block.lines[line_ix];
                if has_veil {
                    let start = block.line_starts[line_ix];
                    let end = (start + line.len()).min(self.flat.text.len());
                    let local_veil = local_line_veil_spans(&self.veil_spans, &(start..end));
                    if !local_veil.is_empty() {
                        let runs =
                            apply_veil(slice_text_runs(&self.flat.runs, start..end), &local_veil);
                        if let Ok(veiled) = window.text_system().shape_text(
                            SharedString::new(&self.flat.text[start..end]),
                            block.font_size,
                            &runs,
                            block.wrap_width,
                            None,
                        ) {
                            if let Some(veiled_line) = veiled.first() {
                                let _ = veiled_line.paint(
                                    origin,
                                    block.line_height,
                                    *align,
                                    Some(bounds),
                                    window,
                                    cx,
                                );
                                continue;
                            }
                        }
                    }
                }
                let _ = line.paint(origin, block.line_height, *align, Some(bounds), window, cx);
            }
        }
    }
}

fn text_element(flat: &Rc<FlatText>, key: TextKey, ctx: &Ctx) -> AnyElement {
    let veil_spans = ctx
        .cache
        .filter(|cache| ctx.animate_streaming && cache.streaming)
        .and_then(|cache| cache.veil)
        .map(|veil| {
            veil.borrow_mut()
                .advance(key.index, flat.text.as_ref(), ctx.now)
        })
        .unwrap_or_default();

    if ctx.math_enabled
        && let Some(data) = flat.math.clone()
    {
        return math_text::element(flat.clone(), data, key, ctx, true, veil_spans);
    }
    if let Some(data) = flat.prose_flow.clone() {
        return math_text::element(flat.clone(), data, key, ctx, false, veil_spans);
    }
    if flat.math.is_none()
        && flat.links.is_empty()
        && flat.code_ranges.is_empty()
        && flat.kbd_ranges.is_empty()
        && flat.mark_ranges.is_empty()
        && flat.sup_ranges.is_empty()
        && flat.sub_ranges.is_empty()
    {
        return div()
            .w_full()
            .min_w_0()
            .cursor(CursorStyle::IBeam)
            .child(CachedWrappedText {
                flat: flat.clone(),
                key,
                geometry: CachedTextGeometry::default(),
                selection: ctx.selection.clone(),
                search: ctx.search.clone(),
                palette: *ctx.palette,
                block_break: ctx.take_block_break(),
                veil_spans,
            })
            .into_any_element();
    }

    let runs = if veil_spans.is_empty() {
        flat.runs.clone()
    } else {
        apply_veil(flat.runs.clone(), &veil_spans)
    };
    text_element_with_selection(
        flat,
        runs,
        key,
        ctx.selection.clone(),
        ctx.search.clone(),
        ctx.link_handler.clone(),
        ctx.palette.code_wash,
        ctx.palette.selection,
        ctx.palette.search_match,
        ctx.palette.active_search_match,
        ctx.take_block_break(),
    )
}

/// A selectable styled line outside the markdown block renderer.
///
/// Diff viewers and other virtualized code surfaces can share the transcript's
/// cross-element selection behavior without manufacturing a markdown tree.
/// The caller supplies a stable key in paint order and decides whether copying
/// across this element should insert a paragraph break or a single newline.
pub fn selectable_flat_text(
    flat: &FlatText,
    key: TextKey,
    selection: TranscriptSelection,
    code_wash: Hsla,
    selection_wash: Hsla,
    block_break: bool,
) -> AnyElement {
    text_element_with_selection(
        flat,
        flat.runs.clone(),
        key,
        selection,
        None,
        None,
        code_wash,
        selection_wash,
        gpui::transparent_black(),
        gpui::transparent_black(),
        block_break,
    )
}

/// A selectable plain-text element: user messages, tool output, anything that
/// is not markdown but still takes part in transcript-wide selection.
pub fn plain_text(
    text: impl Into<SharedString>,
    family: &'static str,
    weight: FontWeight,
    color: Hsla,
    ctx: &Ctx,
) -> AnyElement {
    let key = ctx.next_key();
    let flat = ctx.flat(key.index, || flatten_plain(text, family, weight, color));
    text_element(&flat, key, ctx)
}

/// A zero-size canvas that clears the frame's registry. Paint it *before* any
/// transcript text so the registry holds exactly this frame's visible elements.
pub fn frame_reset(selection: TranscriptSelection) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |_, _, _, _| selection.registry.borrow_mut().clear(),
    )
    .absolute()
    .w(px(0.0))
    .h(px(0.0))
}

// ── Selection geometry and input ───────────────────────────────────────────

/// Wash boxes for one byte range: one box per visual row the range covers, in
/// window coordinates, from the laid-out text's own geometry. `pad_x` overhangs
/// horizontally (inline code) and `inset_y` shrinks vertically; a selection
/// wash passes zero for both so its boxes tile seamlessly across wrapped rows.
fn range_rects(
    layout: &TextLayout,
    range: &Range<usize>,
    pad_x: f32,
    inset_y: f32,
) -> Vec<Bounds<Pixels>> {
    if range.is_empty() || layout_missing(layout) {
        return Vec::new();
    }
    let lines = layout.line_layouts();
    lines_range_rects(
        lines.iter().map(|line| &**line),
        layout.bounds(),
        layout.line_height(),
        range,
        pad_x,
        inset_y,
    )
}

fn lines_range_rects<'a>(
    lines: impl Iterator<Item = &'a gpui::WrappedLineLayout>,
    bounds: Bounds<Pixels>,
    line_height: Pixels,
    range: &Range<usize>,
    pad_x: f32,
    inset_y: f32,
) -> Vec<Bounds<Pixels>> {
    let mut rects = Vec::new();
    let mut row_top = bounds.top();
    let mut line_start = 0;

    // A soft-wrap boundary belongs to both adjacent rows, but GPUI's generic
    // `position_for_index` gives it the preceding row's caret affinity. Walking
    // with that API therefore has to jump beyond the boundary to make progress,
    // dropping the first glyph of every continuation row. Use the shaped wrap
    // boundaries directly, as Zed's Markdown renderer does, so adjacent visual
    // rows share the exact same byte boundary without a gap.
    for line in lines {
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

        for (row_end, row_end_x) in row_ends {
            let selected_start = range.start.max(row_start);
            let selected_end = range.end.min(row_end);
            if selected_start < selected_end {
                let x_for_index =
                    |index| bounds.left() + unwrapped.x_for_index(index - line_start) - row_start_x;
                let start_x = x_for_index(selected_start);
                let end_x = x_for_index(selected_end);
                if end_x > start_x {
                    rects.push(Bounds::new(
                        point(start_x - px(pad_x), row_top + px(inset_y)),
                        size(
                            end_x - start_x + px(2.0 * pad_x),
                            line_height - px(2.0 * inset_y),
                        ),
                    ));
                }
            }

            row_start = row_end;
            row_start_x = row_end_x;
            row_top += line_height;
        }

        // `TextLayout` separates hard lines with one newline byte, which has
        // no glyph box of its own.
        line_start = line_end + 1;
        if line_start > range.end {
            break;
        }
    }
    rects
}

/// Painted glyph boxes for a byte range in a registered text element.
/// Find-in-page uses this after a virtualized row mounts to reveal the exact
/// wrapped line rather than stopping at the top of a long message.
pub fn text_range_bounds(layout: &TextGeometry, range: &Range<usize>) -> Vec<Bounds<Pixels>> {
    match layout {
        TextGeometry::Text(layout) => range_rects(layout, range, 0.0, 0.0),
        TextGeometry::CachedText(layout) => layout.range_rects(range, 0.0, 0.0),
        TextGeometry::Math(layout) => layout.range_rects(range),
    }
}

/// `TextLayout::bounds` panics before prepaint has run. A row that was spliced
/// this frame can reach paint with a fresh layout, so probe first.
fn layout_missing(layout: &TextLayout) -> bool {
    layout.line_layouts().is_empty()
}

/// The registry entry containing `position`, else the nearest by vertical
/// distance so a drag through a gutter or between blocks clamps sensibly.
fn registry_point(
    registry: &SelectionRegistry<TextGeometry>,
    position: Point<Pixels>,
) -> Option<(usize, usize)> {
    let mut best: Option<(usize, f32)> = None;
    for (index, entry) in registry.entries().iter().enumerate() {
        if entry.geometry.is_missing() {
            continue;
        }
        let bounds = entry.geometry.bounds();
        let distance = if position.y < bounds.top() {
            f32::from(bounds.top() - position.y)
        } else if position.y > bounds.bottom() {
            f32::from(position.y - bounds.bottom())
        } else {
            0.0
        };
        if best.is_none_or(|(_, best)| distance < best) {
            best = Some((index, distance));
        }
        if distance == 0.0 {
            break;
        }
    }
    let (index, _) = best?;
    let offset = match registry.entries()[index]
        .geometry
        .index_for_position(position)
    {
        Ok(offset) | Err(offset) => offset,
    };
    Some((index, offset))
}

/// Install the frame's selection mouse listeners.
///
/// These live once per frame at the transcript root rather than once per
/// painted text element: the registry already holds every element's geometry,
/// so three closures replace three-per-element and a mouse move costs one
/// registry scan instead of one dispatch per visible paragraph.
pub fn install_selection_input(window: &mut Window, state: &TranscriptSelection) {
    window.on_mouse_event({
        let state = state.clone();
        move |event: &MouseDownEvent, phase, window, _| {
            if phase != DispatchPhase::Bubble || event.button != MouseButton::Left {
                return;
            }
            let registry = state.registry.borrow();
            let hit = registry.entries().iter().enumerate().find(|(_, entry)| {
                !entry.geometry.is_missing() && entry.geometry.bounds().contains(&event.position)
            });
            let mut selection = state.selection.borrow_mut();
            match hit {
                Some((_, entry)) => {
                    let offset = match entry.geometry.index_for_position(event.position) {
                        Ok(offset) | Err(offset) => offset,
                    };
                    match event.click_count {
                        2 => selection.begin_with_granularity(
                            entry.key.clone(),
                            entry.text.clone(),
                            match &entry.geometry {
                                TextGeometry::Math(layout) => layout.tag_range_at(event.position),
                                _ => None,
                            }
                            .unwrap_or_else(|| word_range(&entry.text, offset)),
                            SelectionGranularity::Word,
                        ),
                        count if count >= 3 => selection.begin_with_granularity(
                            entry.key.clone(),
                            entry.text.clone(),
                            line_range(&entry.text, offset),
                            SelectionGranularity::Paragraph,
                        ),
                        _ => selection.begin(entry.key.clone(), offset),
                    }
                    drop(selection);
                    drop(registry);
                    window.refresh();
                }
                None => {
                    let had_selection = !selection.is_empty();
                    selection.clear();
                    drop(selection);
                    drop(registry);
                    if had_selection {
                        window.refresh();
                    }
                }
            }
        }
    });

    window.on_mouse_event({
        let state = state.clone();
        move |event: &MouseMoveEvent, phase, window, _| {
            if phase != DispatchPhase::Bubble || !event.dragging() {
                return;
            }
            let registry = state.registry.borrow();
            let anchor = {
                let selection = state.selection.borrow();
                selection
                    .anchor()
                    .cloned()
                    .and_then(|key| {
                        selection
                            .drag_state(&key)
                            .map(|(range, granularity)| (key, range, granularity))
                    })
                    .and_then(|(key, range, granularity)| {
                        registry
                            .position(&key)
                            .map(|index| (index, range, granularity))
                    })
            };
            // The anchor scrolling out of the frame keeps the existing spans
            // rather than collapsing the selection.
            let Some((anchor_index, anchor_range, granularity)) = anchor else {
                return;
            };
            let Some(head) = registry_point(&registry, event.position) else {
                return;
            };
            let spans = registry.resolve_granularity(anchor_index, anchor_range, head, granularity);
            drop(registry);
            if state.selection.borrow_mut().set_spans(spans) {
                window.refresh();
            }
        }
    });

    window.on_mouse_event({
        let state = state.clone();
        move |_: &MouseUpEvent, phase, _, _| {
            if phase != DispatchPhase::Bubble {
                return;
            }
            let key = state.selection.borrow().anchor().cloned();
            if let Some(key) = key {
                state.selection.borrow_mut().end_drag(&key);
            }
        }
    });
}

// ── Blocks ─────────────────────────────────────────────────────────────────

/// Per-top-level-block ordinal stride: an element's ordinal is
/// `block_index << 16 | position_within_block`. Deriving keys from the
/// block's document index rather than a running document counter means a
/// walk that skips leading blocks ([`markdown_tail`]) hands every rendered
/// block exactly the flatten-cache and veil keys a full walk would, so the
/// two can alternate without thrashing either.
const BLOCK_ORDINAL_STRIDE_BITS: u32 = 16;

fn block_ordinal_base(block_ix: usize) -> usize {
    block_ix << BLOCK_ORDINAL_STRIDE_BITS
}

/// Find every non-empty regex match in the text elements produced by the
/// markdown renderer, in paint order. This deliberately walks the same block
/// shapes and advances the same element ordinals as [`render_block`], keeping
/// off-screen search results aligned with the exact glyph ranges that appear
/// once their virtualized transcript row mounts.
pub fn markdown_search_matches(
    source: &str,
    regex: &Regex,
    cap: usize,
) -> (Vec<TextSearchMatch>, bool) {
    let tree = super::parser::parse(source);
    let mut matches = Vec::new();
    for (block_ix, top) in tree.blocks.iter().enumerate() {
        let mut ordinal = block_ordinal_base(block_ix);
        if search_block(&top.block, &mut ordinal, regex, cap, &mut matches) {
            return (matches, true);
        }
    }
    (matches, false)
}

/// Find matches in one non-markdown text element.
pub fn plain_search_matches(
    text: &str,
    ordinal: usize,
    regex: &Regex,
    cap: usize,
) -> (Vec<TextSearchMatch>, bool) {
    let mut matches = Vec::new();
    let limited = search_text(text, ordinal, regex, cap, &mut matches);
    (matches, limited)
}

fn search_block(
    block: &Block,
    ordinal: &mut usize,
    regex: &Regex,
    cap: usize,
    matches: &mut Vec<TextSearchMatch>,
) -> bool {
    match block {
        Block::Paragraph { runs } | Block::Heading { runs, .. } => {
            let text = runs.iter().map(|run| run.text.as_str()).collect::<String>();
            let current = *ordinal;
            *ordinal += 1;
            search_text(&text, current, regex, cap, matches)
        }
        Block::CodeBlock { code, .. }
        | Block::DisplayMath { latex: code }
        | Block::Mermaid { source: code } => {
            let current = *ordinal;
            *ordinal += 1;
            search_text(code, current, regex, cap, matches)
        }
        Block::Image(_) => {
            // The renderer consumes an ordinal for the image id, but its alt
            // caption is not a selectable/shaped text element and therefore
            // has no glyph geometry for a find highlight.
            *ordinal += 1;
            false
        }
        Block::ImageRow { images } => {
            *ordinal += images.len();
            false
        }
        Block::BlockQuote { children }
        | Block::Alert { children, .. }
        | Block::Aligned { children, .. } => children
            .iter()
            .any(|child| search_block(child, ordinal, regex, cap, matches)),
        Block::Details {
            summary, children, ..
        } => {
            // 1 ordinal for the details toggle ID, then 1 for summary text, then children.
            *ordinal += 1;
            let summary_text = summary
                .iter()
                .map(|run| run.text.as_str())
                .collect::<String>();
            let summary_ord = *ordinal;
            *ordinal += 1;
            if search_text(&summary_text, summary_ord, regex, cap, matches) {
                return true;
            }
            children
                .iter()
                .any(|child| search_block(child, ordinal, regex, cap, matches))
        }
        Block::List { items, .. } => items.iter().any(|item| {
            item.blocks
                .iter()
                .any(|child| search_block(child, ordinal, regex, cap, matches))
        }),
        Block::DefinitionList { items } => items.iter().any(|item| {
            let term_text = item
                .term
                .iter()
                .map(|r| r.text.as_str())
                .collect::<String>();
            let term_ord = *ordinal;
            *ordinal += 1;
            if search_text(&term_text, term_ord, regex, cap, matches) {
                return true;
            }
            item.definitions
                .iter()
                .any(|child| search_block(child, ordinal, regex, cap, matches))
        }),
        Block::Footnotes { items } => items.iter().any(|item| {
            item.blocks
                .iter()
                .any(|child| search_block(child, ordinal, regex, cap, matches))
        }),
        Block::Frontmatter { entries } => entries.iter().any(|(key, value)| {
            let key_ord = *ordinal;
            *ordinal += 1;
            if search_text(key, key_ord, regex, cap, matches) {
                return true;
            }
            let val_ord = *ordinal;
            *ordinal += 1;
            search_text(value, val_ord, regex, cap, matches)
        }),
        Block::Table { header, rows, .. } => header
            .iter()
            .chain(rows.iter().flat_map(|row| row.iter()))
            .any(|cell| {
                let text = cell.iter().map(|run| run.text.as_str()).collect::<String>();
                let current = *ordinal;
                *ordinal += 1;
                search_text(&text, current, regex, cap, matches)
            }),
        Block::Rule => false,
    }
}

fn search_text(
    text: &str,
    ordinal: usize,
    regex: &Regex,
    cap: usize,
    matches: &mut Vec<TextSearchMatch>,
) -> bool {
    for found in regex.find_iter(text).filter(|found| !found.is_empty()) {
        if matches.len() >= cap {
            return true;
        }
        matches.push(TextSearchMatch {
            ordinal,
            range: found.range(),
        });
    }
    false
}

/// Render a markdown body. Returns `None` when it has no content.
pub fn markdown<'a>(view: &'a MarkdownView, ctx: &Ctx<'a>) -> Option<AnyElement> {
    markdown_capped(view, ctx, usize::MAX)
}

/// Like [`markdown`], but builds only the trailing `max_blocks` top-level
/// blocks. The live reasoning peek shows a tail-pinned viewport while a
/// thought streams, and building the whole growing document every pulse tick
/// made a long think O(document) per frame; the cap makes it O(window).
pub fn markdown_tail<'a>(
    view: &'a MarkdownView,
    ctx: &Ctx<'a>,
    max_blocks: usize,
) -> Option<AnyElement> {
    markdown_capped(view, ctx, max_blocks.max(1))
}

/// Viewport-virtualized top-level block stack for settled long Markdown
/// documents (long assistant messages and right-panel file previews).
///
/// `request_layout` caches each top-level block's measured height and prefix y
/// once per width so subsequent scroll frames return the total height in O(1)
/// without constructing any child elements. `prepaint` and `paint` mount ONLY
/// the blocks intersecting `window.content_mask().bounds` (+ overscan, plus any
/// active search target or active drag-selection anchor span).
struct MarkdownBlocks {
    blocks: Rc<Vec<Block>>,
    flats: Rc<RefCell<HashMap<usize, Rc<FlatText>>>>,
    table_layouts: Rc<RefCell<HashMap<usize, Rc<RefCell<TableLayoutCache>>>>>,
    copied_code_blocks: Rc<RefCell<HashMap<usize, u64>>>,
    details_open: Rc<RefCell<HashMap<usize, bool>>>,
    mermaid_show_code: Rc<RefCell<HashMap<usize, bool>>>,
    layout_cache: Rc<RefCell<BlockLayoutCache>>,
    veil: Option<Rc<RefCell<RowVeil>>>,
    streaming: bool,
    volatile_from: usize,
    animate_streaming: bool,
    row: Rc<str>,
    palette: Palette,
    text_color: Hsla,
    metrics: Metrics,
    selection: TranscriptSelection,
    search: Option<SearchHighlights>,
    link_handler: Option<LinkHandler>,
    prompt_tag_handler: Option<PromptTagHandler>,
    image_scope: Option<ImageScope>,
    math_enabled: bool,
    math_menu: Option<ContextMenuHandle>,
    now: Instant,
}

impl MarkdownBlocks {
    fn build_block(&self, block_ix: usize, top_margin: f32, with_veil: bool) -> AnyElement {
        let veil = with_veil.then(|| self.veil.as_deref()).flatten();
        let ctx = Ctx {
            row: self.row.clone(),
            palette: &self.palette,
            text_color: self.text_color,
            list_depth: 0,
            metrics: self.metrics,
            selection: self.selection.clone(),
            search: self.search.clone(),
            link_handler: self.link_handler.clone(),
            prompt_tag_handler: self.prompt_tag_handler.clone(),
            image_scope: self.image_scope.clone(),
            cache: Some(RenderCache {
                flats: &self.flats,
                table_layouts: &self.table_layouts,
                copied_code_blocks: &self.copied_code_blocks,
                details_open: &self.details_open,
                mermaid_show_code: &self.mermaid_show_code,
                block_layout: &self.layout_cache,
                veil,
                streaming: self.streaming && with_veil,
                volatile_from: self.volatile_from,
            }),
            next_ordinal: Cell::new(block_ordinal_base(block_ix)),
            starts_block: Cell::new(true),
            animate_streaming: self.animate_streaming && with_veil,
            math_enabled: self.math_enabled,
            math_menu: self.math_menu.clone(),
            wrap_math_menu: false,
            now: self.now,
        };
        render_block(&self.blocks[block_ix], top_margin, &ctx)
    }

    fn ensure_measured(&self, width: f32, window: &mut Window, cx: &mut gpui::App) -> bool {
        let key = (width, self.math_enabled, self.palette, self.metrics);
        let existing_len = {
            let cache = self.layout_cache.borrow();
            if cache.key == Some(key) {
                if cache.heights.len() == self.blocks.len() {
                    return false;
                }
                cache.heights.len().min(self.blocks.len())
            } else {
                0
            }
        };
        let available = size(
            gpui::AvailableSpace::Definite(px(width)),
            gpui::AvailableSpace::MinContent,
        );
        let mut new_margins = Vec::with_capacity(self.blocks.len() - existing_len);
        let mut new_heights = Vec::with_capacity(self.blocks.len() - existing_len);
        for block_ix in existing_len..self.blocks.len() {
            let margin = if block_ix > 0 {
                block_gap_between(
                    &self.blocks[block_ix - 1],
                    &self.blocks[block_ix],
                    &self.metrics,
                )
            } else {
                0.0
            };
            let mut element = self.build_block(block_ix, 0.0, false);
            let measured = element.layout_as_root(available, window, cx);
            new_margins.push(margin);
            new_heights.push(f32::from(measured.height));
        }
        let mut cache = self.layout_cache.borrow_mut();
        if existing_len == 0 {
            cache.key = Some(key);
            cache.margins = new_margins;
            cache.heights = new_heights;
        } else {
            cache.margins.truncate(existing_len);
            cache.heights.truncate(existing_len);
            cache.margins.extend(new_margins);
            cache.heights.extend(new_heights);
        }
        cache.recompute_prefix();
        true
    }

    fn visible_block_indices(
        &self,
        bounds: Bounds<Pixels>,
        clip: Bounds<Pixels>,
    ) -> (Vec<usize>, Vec<(f32, f32)>) {
        let vis_top = f32::from(clip.top() - bounds.origin.y) - VIRTUALIZE_OVERSCAN_PX;
        let vis_bottom = f32::from(clip.bottom() - bounds.origin.y) + VIRTUALIZE_OVERSCAN_PX;

        let active_search_block = self
            .search
            .as_ref()
            .and_then(|s| s.active.as_ref())
            .map(|found| found.ordinal >> BLOCK_ORDINAL_STRIDE_BITS)
            .filter(|&ix| ix < self.blocks.len());

        let drag_anchor_block = {
            let selection = self.selection.selection.borrow();
            selection.anchor().and_then(|anchor_key| {
                (anchor_key.row == self.row && selection.drag_anchor(anchor_key).is_some())
                    .then_some(anchor_key.index >> BLOCK_ORDINAL_STRIDE_BITS)
                    .filter(|&ix| ix < self.blocks.len())
            })
        };

        let cache = self.layout_cache.borrow();
        let count = cache.heights.len();
        let mut lo = 0usize;
        let mut hi = count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if cache.prefix_y[mid] + cache.heights[mid] < vis_top {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let mut start_ix = lo;
        let mut end_ix = cache.prefix_y.partition_point(|&y| y <= vis_bottom);
        if start_ix > end_ix {
            start_ix = end_ix;
        }
        if let Some(anchor_ix) = drag_anchor_block {
            if start_ix == end_ix {
                start_ix = anchor_ix;
                end_ix = anchor_ix + 1;
            } else {
                start_ix = start_ix.min(anchor_ix);
                end_ix = end_ix.max(anchor_ix + 1);
            }
        }
        let mut indices = Vec::with_capacity((end_ix - start_ix) + 1);
        if let Some(active_ix) = active_search_block
            && active_ix < start_ix
        {
            indices.push(active_ix);
        }
        indices.extend(start_ix..end_ix);
        if let Some(active_ix) = active_search_block
            && active_ix >= end_ix
        {
            indices.push(active_ix);
        }
        let positions = indices
            .iter()
            .map(|&ix| (cache.prefix_y[ix], cache.heights[ix]))
            .collect();
        (indices, positions)
    }
}

enum MarkdownBlocksLayout {
    Virtualized {
        cached_width: f32,
    },
    Full {
        children: Vec<(AnyElement, gpui::LayoutId, f32)>,
    },
}

impl gpui::Element for MarkdownBlocks {
    type RequestLayoutState = MarkdownBlocksLayout;
    type PrepaintState = Vec<AnyElement>;

    fn id(&self) -> Option<gpui::ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut gpui::App,
    ) -> (gpui::LayoutId, Self::RequestLayoutState) {
        let cached_width = {
            let cache = self.layout_cache.borrow();
            cache.key.and_then(|(w, math, pal, met)| {
                (math == self.math_enabled && pal == self.palette && met == self.metrics)
                    .then_some(w)
            })
        };

        if let Some(cached_width) = cached_width {
            // Incremental streaming fast path: if a streaming append added or
            // dirtied the trailing 1–2 blocks, measure ONLY those tail blocks
            // against `cached_width` while keeping every settled prefix block's
            // cached height untouched.
            if self.layout_cache.borrow().heights.len() != self.blocks.len() {
                self.ensure_measured(cached_width, window, cx);
            }
            let total_height = self.layout_cache.borrow().total_height;
            let mut style = gpui::Style::default();
            style.size.width = relative(1.0).into();
            style.size.height = px(total_height).into();
            let layout_id = window.request_layout(style, None, cx);
            return (
                layout_id,
                MarkdownBlocksLayout::Virtualized { cached_width },
            );
        }

        // Cold cache (first frame at a new style or document): let Taffy lay
        // out the blocks normally so frame 1 gets exact height with zero jump,
        // then harvest each child's `layout_bounds` into `BlockLayoutCache`
        // during `prepaint`.
        let veil_from = self.blocks.len().saturating_sub(3);
        let use_veil = self.streaming && self.animate_streaming && self.veil.is_some();
        if use_veil && let Some(veil) = &self.veil {
            veil.borrow_mut().begin_frame();
        }
        let mut children = Vec::with_capacity(self.blocks.len());
        let mut layout_ids = Vec::with_capacity(self.blocks.len());
        for block_ix in 0..self.blocks.len() {
            let margin = if block_ix > 0 {
                block_gap_between(
                    &self.blocks[block_ix - 1],
                    &self.blocks[block_ix],
                    &self.metrics,
                )
            } else {
                0.0
            };
            let mut element = self.build_block(block_ix, margin, use_veil && block_ix >= veil_from);
            let child_id = element.request_layout(window, cx);
            layout_ids.push(child_id);
            children.push((element, child_id, margin));
        }
        if use_veil && let Some(veil) = &self.veil {
            veil.borrow_mut().finish_frame();
            if veil.borrow().is_fading() {
                crate::ui::motion::pulse_lease(window.current_view(), cx);
            }
        }
        let mut style = gpui::Style::default();
        style.display = gpui::Display::Flex;
        style.flex_direction = gpui::FlexDirection::Column;
        style.size.width = relative(1.0).into();
        let layout_id = window.request_layout(style, layout_ids, cx);
        (layout_id, MarkdownBlocksLayout::Full { children })
    }

    fn prepaint(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        layout_state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut gpui::App,
    ) -> Self::PrepaintState {
        let clip = window.content_mask().bounds;
        match layout_state {
            MarkdownBlocksLayout::Full { children } => {
                let width = f32::from(bounds.size.width).max(1.0);
                let mut margins = Vec::with_capacity(children.len());
                let mut heights = Vec::with_capacity(children.len());
                for (_, child_id, margin) in children.iter() {
                    let child_bounds = window.layout_bounds(*child_id);
                    margins.push(*margin);
                    heights.push(f32::from(child_bounds.size.height));
                }
                {
                    let mut cache = self.layout_cache.borrow_mut();
                    cache.key = Some((width, self.math_enabled, self.palette, self.metrics));
                    cache.margins = margins;
                    cache.heights = heights;
                    cache.recompute_prefix();
                }

                let (to_mount, _) = self.visible_block_indices(bounds, clip);
                let mut mounted = Vec::with_capacity(to_mount.len());
                let mut slots: Vec<Option<AnyElement>> =
                    children.drain(..).map(|(el, _, _)| Some(el)).collect();
                for block_ix in to_mount {
                    if let Some(mut element) = slots.get_mut(block_ix).and_then(Option::take) {
                        element.prepaint(window, cx);
                        mounted.push(element);
                    }
                }
                mounted
            }
            MarkdownBlocksLayout::Virtualized { cached_width } => {
                let width = f32::from(bounds.size.width).max(1.0);
                let mut resized = false;
                if (width - *cached_width).abs() > 0.5 {
                    resized = self.ensure_measured(width, window, cx);
                }

                let veil_from = self.blocks.len().saturating_sub(3);
                let use_veil = self.streaming && self.animate_streaming && self.veil.is_some();
                if use_veil && let Some(veil) = &self.veil {
                    veil.borrow_mut().begin_frame();
                }
                let (to_mount, cached_positions) = self.visible_block_indices(bounds, clip);
                let item_space = size(
                    gpui::AvailableSpace::Definite(bounds.size.width),
                    gpui::AvailableSpace::MinContent,
                );
                let mut mounted = Vec::with_capacity(to_mount.len());
                let mut height_updates: Vec<(usize, f32)> = Vec::new();
                for (block_ix, (y, cached_h)) in to_mount.into_iter().zip(cached_positions) {
                    let mut element =
                        self.build_block(block_ix, 0.0, use_veil && block_ix >= veil_from);
                    let measured = element.layout_as_root(item_space, window, cx);
                    let measured_h = f32::from(measured.height);
                    if (measured_h - cached_h).abs() > 0.5 {
                        height_updates.push((block_ix, measured_h));
                    }
                    element.prepaint_at(bounds.origin + point(px(0.0), px(y)), window, cx);
                    mounted.push(element);
                }
                if use_veil && let Some(veil) = &self.veil {
                    veil.borrow_mut().finish_frame();
                    if veil.borrow().is_fading() {
                        crate::ui::motion::pulse_lease(window.current_view(), cx);
                    }
                }

                if !height_updates.is_empty() {
                    let mut cache = self.layout_cache.borrow_mut();
                    for (block_ix, h) in height_updates {
                        if let Some(slot) = cache.heights.get_mut(block_ix) {
                            *slot = h;
                        }
                    }
                    cache.recompute_prefix();
                    resized = true;
                }
                if resized {
                    cx.notify(window.current_view());
                }

                mounted
            }
        }
    }

    fn paint(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        mounted: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut gpui::App,
    ) {
        for element in mounted {
            element.paint(window, cx);
        }
    }
}

fn markdown_capped<'a>(
    view: &'a MarkdownView,
    ctx: &Ctx<'a>,
    max_blocks: usize,
) -> Option<AnyElement> {
    let block_count = view.blocks().count();
    if block_count == 0 {
        if ctx.animate_streaming && view.streaming.get() {
            let mut veil = view.veil.borrow_mut();
            veil.begin_frame();
            veil.finish_frame();
        }
        return None;
    }

    view.sync_style(ctx.palette, &ctx.metrics);

    // Long documents (both settled and live-streaming) mount only the blocks
    // visible in the viewport via `MarkdownBlocks`, keeping both scroll frames
    // and live streaming commits O(visible blocks).
    if max_blocks == usize::MAX && block_count >= VIRTUALIZE_BLOCK_THRESHOLD {
        let volatile_from = block_ordinal_base(view.parser.display_tail_start());
        view.volatile_from.set(volatile_from);
        let streaming = view.streaming.get();
        let element = div().w_full().min_w_0().child(MarkdownBlocks {
            blocks: view.display_blocks_snapshot(),
            flats: view.flats.clone(),
            table_layouts: view.table_layouts.clone(),
            copied_code_blocks: view.copied_code_blocks.clone(),
            details_open: view.details_open.clone(),
            mermaid_show_code: view.mermaid_show_code.clone(),
            layout_cache: view.block_layout.clone(),
            veil: (streaming && ctx.animate_streaming).then(|| view.veil.clone()),
            streaming,
            volatile_from,
            animate_streaming: ctx.animate_streaming,
            row: ctx.row.clone(),
            palette: *ctx.palette,
            text_color: ctx.text_color,
            metrics: ctx.metrics,
            selection: ctx.selection.clone(),
            search: ctx.search.clone(),
            link_handler: ctx.link_handler.clone(),
            prompt_tag_handler: ctx.prompt_tag_handler.clone(),
            image_scope: ctx.image_scope.clone(),
            math_enabled: ctx.math_enabled,
            math_menu: ctx.math_menu.clone(),
            now: ctx.now,
        });
        return Some(
            if ctx.math_enabled
                && ctx.wrap_math_menu
                && let Some(menu) = &ctx.math_menu
            {
                context_menu(
                    element,
                    SharedString::from(format!("math-menu-{}", ctx.row)),
                    menu,
                    |_| Vec::new(),
                )
            } else {
                element.into_any_element()
            },
        );
    }

    let blocks = view.blocks().collect::<Vec<_>>();
    let (&last, leading) = blocks.split_last()?;
    let ctx = ctx.with_cache(view);
    if ctx.animate_streaming && view.streaming.get() {
        view.veil.borrow_mut().begin_frame();
    }
    let first = blocks.len().saturating_sub(max_blocks);
    let mut children = Vec::with_capacity(blocks.len() - first);
    let mut prev_block: Option<&Block> = None;
    for (block_ix, block) in leading.iter().enumerate().skip(first) {
        ctx.next_ordinal.set(block_ordinal_base(block_ix));
        let top_margin =
            prev_block.map_or(0.0, |prev| block_gap_between(prev, block, &ctx.metrics));
        children.push(render_block(block, top_margin, &ctx));
        prev_block = Some(block);
        debug_assert!(
            ctx.next_ordinal.get() - block_ordinal_base(block_ix) < 1 << BLOCK_ORDINAL_STRIDE_BITS,
            "a single block overflowed its ordinal stride"
        );
    }
    // Everything before the final block is settled, so its flattened elements
    // stay cacheable across appends.
    let last_base = block_ordinal_base(blocks.len() - 1);
    ctx.next_ordinal.set(last_base);
    view.volatile_from
        .set(block_ordinal_base(view.parser.display_tail_start()));
    let last_margin = prev_block.map_or(0.0, |prev| block_gap_between(prev, last, &ctx.metrics));
    children.push(render_block(last, last_margin, &ctx));
    if ctx.animate_streaming && view.streaming.get() {
        // Every element visible on the attach pass has synchronously adopted
        // its baseline. Elements introduced by later appends should now fade.
        view.veil.borrow_mut().finish_frame();
    }

    let element = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .children(children);
    Some(
        if ctx.math_enabled
            && ctx.wrap_math_menu
            && let Some(menu) = &ctx.math_menu
        {
            context_menu(
                element,
                SharedString::from(format!("math-menu-{}", ctx.row)),
                menu,
                |_| Vec::new(),
            )
        } else {
            element.into_any_element()
        },
    )
}

fn render_block_sequence(blocks: &[Block], gap_scale: f32, ctx: &Ctx) -> Vec<AnyElement> {
    let mut rendered = Vec::with_capacity(blocks.len());
    for (index, block) in blocks.iter().enumerate() {
        let top_margin = if index > 0 {
            (block_gap_between(&blocks[index - 1], block, &ctx.metrics) * gap_scale).round()
        } else {
            0.0
        };
        rendered.push(render_block(block, top_margin, ctx));
    }
    rendered
}

fn render_block(block: &Block, top_margin: f32, ctx: &Ctx) -> AnyElement {
    ctx.starts_block.set(true);
    match block {
        Block::Paragraph { runs } => {
            let key = ctx.next_key();
            let flat = ctx.flat(key.index, || {
                flatten(runs, ctx.palette, FontWeight::NORMAL, ctx.text_color)
            });
            div()
                .w_full()
                .min_w_0()
                .when(top_margin > 0.0, |element| element.mt(px(top_margin)))
                .text_size(px(ctx.metrics.text_size))
                .line_height(px(ctx.metrics.line_height))
                .child(text_element(&flat, key, ctx))
                .into_any_element()
        }
        Block::Heading {
            level, runs, align, ..
        } => {
            let (size, line_height, weight) = heading_metrics(*level, &ctx.metrics);
            let color = if *level >= 6 {
                ctx.palette.secondary
            } else {
                ctx.text_color
            };
            let key = ctx.next_key();
            let flat = ctx.flat(key.index, || flatten(runs, ctx.palette, weight, color));
            div()
                .w_full()
                .min_w_0()
                .when(top_margin > 0.0, |element| element.mt(px(top_margin)))
                .text_size(px(size))
                .line_height(px(line_height))
                .map(|el| match align {
                    BlockAlign::Left => el,
                    BlockAlign::Center => el.text_center(),
                    BlockAlign::Right => el.text_right(),
                })
                .child(text_element(&flat, key, ctx))
                .into_any_element()
        }
        Block::Image(item) => render_image(item, top_margin, ctx),
        Block::ImageRow { images } => render_image_row(images, top_margin, ctx),
        Block::DisplayMath { latex } => {
            let key = ctx.next_key();
            let flat = ctx.flat(key.index, || {
                let mut flat = flatten_plain(
                    latex.clone(),
                    MONO_FAMILY,
                    FontWeight::NORMAL,
                    ctx.text_color,
                );
                flat.math = Some(Rc::new(math_text::MathData::new(vec![
                    math_text::MathSpan {
                        range: 0..latex.len(),
                        latex: std::sync::Arc::from(latex.as_str()),
                        display: true,
                    },
                ])));
                flat
            });
            div()
                .w_full()
                .min_w_0()
                .when(top_margin > 0.0, |element| element.mt(px(top_margin)))
                .py(px(4.0))
                .text_size(px(ctx.metrics.text_size))
                .line_height(px(ctx.metrics.line_height))
                .child(text_element(&flat, key, ctx))
                .into_any_element()
        }
        Block::CodeBlock { language, code } => {
            render_code_block(language.as_deref(), code, top_margin, ctx)
        }
        Block::Mermaid { source } => render_mermaid(source, top_margin, ctx),
        Block::BlockQuote { children } => {
            let quote_ctx = ctx.with_text_color(ctx.palette.secondary);
            let rendered = render_block_sequence(children, 0.85, &quote_ctx);
            ctx.sync_child_state(&quote_ctx);
            div()
                .w_full()
                .min_w_0()
                .when(top_margin > 0.0, |element| element.mt(px(top_margin)))
                .py(px(2.0))
                .flex()
                .gap(px(14.0))
                .child(
                    div()
                        .w(px(3.0))
                        .flex_none()
                        .rounded_full()
                        .bg(ctx.palette.border_strong),
                )
                .child(
                    div()
                        // flex_auto, not flex_1: a zero flex-basis erases the
                        // content's intrinsic width, collapsing shrink-wrapped
                        // user bubbles to the quote bar.
                        .flex_auto()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .children(rendered),
                )
                .into_any_element()
        }
        Block::Alert { kind, children } => render_alert(*kind, children, top_margin, ctx),
        Block::List {
            ordered_start,
            items,
        } => render_list(*ordered_start, items, top_margin, ctx),
        Block::Table {
            header,
            rows,
            align,
        } => render_table(header, rows, align, top_margin, ctx),
        Block::Details {
            summary,
            open,
            children,
        } => render_details(summary, *open, children, top_margin, ctx),
        Block::Aligned { align, children } => render_aligned(*align, children, top_margin, ctx),
        Block::DefinitionList { items } => render_definition_list(items, top_margin, ctx),
        Block::Footnotes { items } => render_footnotes(items, top_margin, ctx),
        Block::Frontmatter { entries } => render_frontmatter(entries, top_margin, ctx),
        Block::Rule => div()
            .w_full()
            .h(px(1.0))
            .mt(px(top_margin + 4.0))
            .mb(px(4.0))
            .bg(ctx.palette.border_strong)
            .into_any_element(),
    }
}

fn render_list(
    ordered_start: Option<u64>,
    items: &[ListItem],
    top_margin: f32,
    ctx: &Ctx,
) -> AnyElement {
    let max_ordered =
        ordered_start.map(|start| start.saturating_add(items.len().saturating_sub(1) as u64));
    let has_tasks = items.iter().any(|item| item.task.is_some());
    let task_box = task_checkbox_size(&ctx.metrics);
    let mut marker_width: f32 = match max_ordered {
        Some(n) if n >= 100 => 36.0,
        Some(n) if n >= 10 => 30.0,
        Some(_) => 24.0,
        None => 18.0,
    };
    if has_tasks {
        marker_width = marker_width.max(task_box + 10.0);
    }
    let bullet_glyph = match ctx.list_depth {
        0 => "•",
        1 => "◦",
        _ => "▪",
    };
    let item_gap = (ctx.metrics.block_gap * 0.65).round().max(6.0);
    let nested_ctx = ctx.with_nested_list();
    let rendered = items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let marker = match (ordered_start, item.task) {
                (_, Some(checked)) => div()
                    .w(px(marker_width))
                    .flex_none()
                    .flex()
                    .justify_start()
                    .child(checkbox(checked, task_box, ctx))
                    .into_any_element(),
                (Some(start), None) => marker_text(
                    format!("{}.", start + index as u64),
                    marker_width,
                    true,
                    ctx,
                ),
                (None, None) => marker_text(bullet_glyph.to_owned(), marker_width, false, ctx),
            };
            let blocks = match item.task {
                Some(true) => {
                    let checked_ctx = nested_ctx.with_text_color(ctx.palette.tertiary);
                    let blocks = render_block_sequence(&item.blocks, 0.75, &checked_ctx);
                    nested_ctx.sync_child_state(&checked_ctx);
                    blocks
                }
                Some(false) => {
                    let unchecked_ctx = nested_ctx.with_text_color(ctx.palette.text);
                    let blocks = render_block_sequence(&item.blocks, 0.75, &unchecked_ctx);
                    nested_ctx.sync_child_state(&unchecked_ctx);
                    blocks
                }
                None => render_block_sequence(&item.blocks, 0.75, &nested_ctx),
            };
            div()
                .w_full()
                .min_w_0()
                .flex()
                .items_start()
                .child(marker)
                .child(
                    div()
                        // flex_auto, not flex_1: a zero flex-basis erases the
                        // content's intrinsic width, collapsing shrink-wrapped
                        // user bubbles to the marker column.
                        .flex_auto()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .children(blocks),
                )
                .into_any_element()
        })
        .collect::<Vec<_>>();
    ctx.sync_child_state(&nested_ctx);

    div()
        .w_full()
        .min_w_0()
        .when(top_margin > 0.0, |element| element.mt(px(top_margin)))
        .pl(px(if ctx.list_depth == 0 { 4.0 } else { 2.0 }))
        .flex()
        .flex_col()
        .gap(px(item_gap))
        .children(rendered)
        .into_any_element()
}

/// A list marker. Markers are not selectable: they are generated ornament, not
/// content the user typed, so they stay out of the selection registry.
fn marker_text(label: String, width: f32, right_align: bool, ctx: &Ctx) -> AnyElement {
    div()
        .w(px(width))
        .flex_none()
        .flex()
        .when(right_align, |element| element.justify_end().pr(px(6.0)))
        .when(!right_align, |element| element.justify_start().pl(px(2.0)))
        .text_size(px(ctx.metrics.text_size))
        .line_height(px(ctx.metrics.line_height))
        .text_color(ctx.palette.tertiary)
        .child(SharedString::from(label))
        .into_any_element()
}

fn task_checkbox_size(metrics: &Metrics) -> f32 {
    (metrics.text_size * 1.07).round().clamp(14.0, 18.0)
}

fn checkbox(checked: bool, box_size: f32, ctx: &Ctx) -> AnyElement {
    let check_ink: Hsla = if ctx.palette.is_dark {
        gpui::rgb(0x141416).into()
    } else {
        gpui::rgb(0xFFFFFF).into()
    };
    div()
        .size(px(box_size))
        .my(px(((ctx.metrics.line_height - box_size) / 2.0).max(0.0)))
        .flex_none()
        .rounded(tokens::radius::xs())
        .border_1()
        .border_color(if checked {
            ctx.palette.link
        } else {
            ctx.palette.tertiary.opacity(0.45)
        })
        .when(checked, |element| element.bg(ctx.palette.link))
        .flex()
        .items_center()
        .justify_center()
        .when(checked, |element| {
            element.child(crate::ui::icon(
                "icons/check.svg",
                (box_size - 4.0).max(9.0),
                check_ink,
            ))
        })
        .into_any_element()
}

/// Official GitHub Alert callout (`[!NOTE]`, `[!TIP]`, `[!IMPORTANT]`, `[!WARNING]`, `[!CAUTION]`).
/// Pairs a semantic accent color with both an icon and a bold text label so
/// meaning is never encoded in color alone.
fn render_alert(kind: AlertKind, children: &[Block], top_margin: f32, ctx: &Ctx) -> AnyElement {
    let (accent, fill, icon_path, label) = ctx.palette.alert(kind);
    let rendered = render_block_sequence(children, 0.85, ctx);
    let inner_radius = px(tokens::radius::concentric(tokens::radius::MD, 1.0));
    div()
        .w_full()
        .min_w_0()
        .when(top_margin > 0.0, |element| element.mt(px(top_margin)))
        .rounded(tokens::radius::md())
        .border_1()
        .border_color(accent.opacity(if ctx.palette.is_dark { 0.25 } else { 0.22 }))
        .bg(fill)
        .overflow_hidden()
        .flex()
        .child(
            div()
                .w(px(3.5))
                .flex_none()
                .rounded_l(inner_radius)
                .bg(accent),
        )
        .child(
            div()
                .flex_auto()
                .min_w_0()
                .px(px(14.0))
                .py(px(10.0))
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(7.0))
                        .child(crate::ui::icon(icon_path, 15.0, accent))
                        .child(
                            div()
                                .text_size(px(ctx.metrics.text_size))
                                .line_height(px((ctx.metrics.line_height - 2.0).max(18.0)))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(accent)
                                .child(SharedString::from(label)),
                        ),
                )
                .children(rendered),
        )
        .into_any_element()
}

/// Capture the Markdown owner during render. GPUI has no current rendering
/// view when it later dispatches a mouse or keyboard click.
#[derive(IntoElement)]
struct MarkdownBlockToggle {
    button: MarkdownToggleButton,
    state: Option<Rc<RefCell<HashMap<usize, bool>>>>,
    layout: Option<Rc<RefCell<BlockLayoutCache>>>,
    ordinal: usize,
    default_value: bool,
}

enum MarkdownToggleButton {
    // Summary text can wrap and contain its own formatted spans and links.
    Details(Box<gpui::Stateful<gpui::Div>>),
    Mermaid { id: SharedString, show_code: bool },
}

impl gpui::RenderOnce for MarkdownBlockToggle {
    fn render(self, window: &mut Window, cx: &mut gpui::App) -> impl IntoElement {
        use crate::ui::button::{ButtonSize, ButtonVariant, button};

        let owner = window.current_view();
        let activate = move |_: &gpui::ClickEvent, _: &mut Window, cx: &mut gpui::App| {
            if let Some(state) = &self.state {
                let mut state = state.borrow_mut();
                let value = state.entry(self.ordinal).or_insert(self.default_value);
                *value = !*value;
            }
            if let Some(layout) = &self.layout {
                layout.borrow_mut().clear();
            }
            cx.notify(owner);
            cx.stop_propagation();
        };
        match self.button {
            MarkdownToggleButton::Details(summary) => summary.on_click(activate).into_any_element(),
            MarkdownToggleButton::Mermaid { id, show_code } => {
                let theme = Theme::current(cx);
                let focus = window
                    .use_keyed_state(id.clone(), cx, |_, cx| cx.focus_handle())
                    .read(cx)
                    .clone();
                button(id, ButtonVariant::Ghost, ButtonSize::Sm, false, &theme)
                    .debug_selector(|| "mermaid-toggle".into())
                    .track_focus(&focus)
                    .text_size(px(11.5))
                    .line_height(px(14.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.text_tertiary)
                    .label(if show_code {
                        tr!("mermaid.diagram")
                    } else {
                        tr!("mermaid.source")
                    })
                    .on_click(move |event, window, cx| {
                        // Keep keyboard toggling available after a pointer click.
                        window.focus(&focus, cx);
                        activate(event, window, cx);
                    })
                    .into_any_element()
            }
        }
    }
}

/// Interactive collapsible `<details><summary>...</summary>...</details>` block.
/// Keyboard-operable (`tab_index(0)`, `focus_visible`, `Enter`/`Space` toggle).
fn render_details(
    summary: &[InlineRun],
    default_open: bool,
    children: &[Block],
    top_margin: f32,
    ctx: &Ctx,
) -> AnyElement {
    let toggle_key = ctx.next_key();
    let toggle_ordinal = toggle_key.index;
    let is_open = ctx
        .cache
        .and_then(|cache| cache.details_open.borrow().get(&toggle_ordinal).copied())
        .unwrap_or(default_open);

    let summary_key = ctx.next_key();
    let summary_flat = ctx.flat(summary_key.index, || {
        flatten(summary, ctx.palette, FontWeight::MEDIUM, ctx.text_color)
    });

    let body = if is_open {
        Some(render_block_sequence(children, 0.9, ctx))
    } else {
        None
    };

    let inner_radius = px(tokens::radius::concentric(tokens::radius::MD, 1.0));
    let header = div()
        .id(SharedString::from(format!(
            "details-{}-{}",
            toggle_key.row, toggle_ordinal
        )))
        .debug_selector(|| "markdown-details-toggle".into())
        .role(gpui::Role::Button)
        .aria_expanded(is_open)
        .aria_label(summary_flat.text.clone())
        .tab_index(0)
        .w_full()
        .min_w_0()
        .px(px(12.0))
        .py(px(8.0))
        .rounded_t(inner_radius)
        .when(!is_open, |el| el.rounded_b(inner_radius))
        .bg(ctx.palette.overlay)
        .border_1()
        .border_color(gpui::transparent_black())
        .focus_visible(|style| style.border_color(ctx.palette.accent))
        .hover(|style| style.bg(ctx.palette.border))
        .cursor_pointer()
        .flex()
        .items_center()
        .gap(px(8.0))
        .child(crate::ui::icon(
            if is_open {
                "icons/chevron-down.svg"
            } else {
                "icons/chevron-right.svg"
            },
            13.0,
            ctx.palette.tertiary,
        ))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(ctx.metrics.text_size))
                .line_height(px(ctx.metrics.line_height))
                .child(text_element(&summary_flat, summary_key, ctx)),
        );

    div()
        .w_full()
        .min_w_0()
        .when(top_margin > 0.0, |element| element.mt(px(top_margin)))
        .rounded(tokens::radius::md())
        .border_1()
        .border_color(ctx.palette.border)
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(MarkdownBlockToggle {
            button: MarkdownToggleButton::Details(Box::new(header)),
            state: ctx.cache.map(|cache| cache.details_open.clone()),
            layout: ctx.cache.map(|cache| cache.block_layout.clone()),
            ordinal: toggle_ordinal,
            default_value: default_open,
        })
        .when_some(body, |el, rendered| {
            el.child(
                div()
                    .w_full()
                    .min_w_0()
                    .px(px(14.0))
                    .py(px(10.0))
                    .border_t_1()
                    .border_color(ctx.palette.border)
                    .flex()
                    .flex_col()
                    .children(rendered),
            )
        })
        .into_any_element()
}

/// Horizontally aligned HTML container (`<div align="center">`, `<center>`, `<p align="right">`).
fn render_aligned(align: BlockAlign, children: &[Block], top_margin: f32, ctx: &Ctx) -> AnyElement {
    let rendered = render_block_sequence(children, 0.9, ctx);
    div()
        .w_full()
        .min_w_0()
        .when(top_margin > 0.0, |element| element.mt(px(top_margin)))
        .flex()
        .flex_col()
        .map(|el| match align {
            BlockAlign::Left => el,
            BlockAlign::Center => el.items_center().text_center(),
            BlockAlign::Right => el.items_end().text_right(),
        })
        .children(rendered)
        .into_any_element()
}

/// HTML `<dl><dt>...</dt><dd>...</dd></dl>` definition list.
fn render_definition_list(items: &[DefinitionItem], top_margin: f32, ctx: &Ctx) -> AnyElement {
    let mut rows = Vec::with_capacity(items.len());
    for item in items {
        let term_key = ctx.next_key();
        let term_flat = ctx.flat(term_key.index, || {
            flatten(
                &item.term,
                ctx.palette,
                FontWeight::SEMIBOLD,
                ctx.text_color,
            )
        });
        let defs = render_block_sequence(&item.definitions, 0.75, ctx);
        rows.push(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_size(px(ctx.metrics.text_size))
                        .line_height(px(ctx.metrics.line_height))
                        .child(text_element(&term_flat, term_key, ctx)),
                )
                .when(!defs.is_empty(), |el| {
                    el.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .pl(px(18.0))
                            .flex()
                            .flex_col()
                            .children(defs),
                    )
                }),
        );
    }
    div()
        .w_full()
        .min_w_0()
        .when(top_margin > 0.0, |element| element.mt(px(top_margin)))
        .flex()
        .flex_col()
        .gap(px((ctx.metrics.block_gap * 0.85).round().max(8.0)))
        .children(rows)
        .into_any_element()
}

/// Document-bottom footnotes section matching GitHub's numbered footnote footer.
fn render_footnotes(items: &[FootnoteItem], top_margin: f32, ctx: &Ctx) -> AnyElement {
    let note_metrics = Metrics {
        text_size: (ctx.metrics.text_size - 1.5).max(12.0),
        line_height: (ctx.metrics.line_height - 4.0).max(18.0),
        code_text_size: (ctx.metrics.code_text_size - 1.0).max(11.5),
        code_line_height: (ctx.metrics.code_line_height - 2.5).max(16.0),
        block_gap: (ctx.metrics.block_gap * 0.7).round().max(6.0),
    };
    let note_ctx = ctx
        .with_text_color(ctx.palette.secondary)
        .with_metrics(note_metrics);
    let mut rendered = Vec::with_capacity(items.len());
    for item in items {
        let blocks = render_block_sequence(&item.blocks, 0.75, &note_ctx);
        rendered.push(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .items_start()
                .gap(px(8.0))
                .child(
                    div()
                        .min_w(px(22.0))
                        .flex_none()
                        .text_right()
                        .text_size(px(note_metrics.text_size))
                        .line_height(px(note_metrics.line_height))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(ctx.palette.tertiary)
                        .child(SharedString::from(format!("{}.", item.number))),
                )
                .child(
                    div()
                        .flex_auto()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .children(blocks),
                ),
        );
    }
    ctx.sync_child_state(&note_ctx);

    div()
        .w_full()
        .min_w_0()
        .when(top_margin > 0.0, |element| element.mt(px(top_margin + 4.0)))
        .pt(px(12.0))
        .border_t_1()
        .border_color(ctx.palette.border)
        .flex()
        .flex_col()
        .gap(px(6.0))
        .children(rendered)
        .into_any_element()
}

/// Compact YAML frontmatter key/value table rendered at the top of a document.
fn render_frontmatter(entries: &[(String, String)], top_margin: f32, ctx: &Ctx) -> AnyElement {
    let text_size = (ctx.metrics.text_size - 1.5).max(12.0);
    let line_height = (ctx.metrics.line_height - 5.0).max(18.0);
    let mut rows = Vec::with_capacity(entries.len());
    for (index, (k, v)) in entries.iter().enumerate() {
        let k_key = ctx.next_key();
        let k_flat = ctx.flat(k_key.index, || {
            flatten_plain(
                k.clone(),
                MONO_FAMILY,
                FontWeight::MEDIUM,
                ctx.palette.tertiary,
            )
        });
        let v_key = ctx.next_key();
        let v_flat = ctx.flat(v_key.index, || {
            flatten_plain(
                v.clone(),
                SANS_FAMILY,
                FontWeight::NORMAL,
                ctx.palette.secondary,
            )
        });
        rows.push(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .items_start()
                .when(index + 1 < entries.len(), |el| {
                    el.border_b_1().border_color(ctx.palette.border)
                })
                .child(
                    div()
                        .w(relative(0.28))
                        .min_w(px(96.0))
                        .px(px(10.0))
                        .py(px(6.0))
                        .bg(ctx.palette.overlay)
                        .border_r_1()
                        .border_color(ctx.palette.border)
                        .text_size(px(text_size))
                        .line_height(px(line_height))
                        .child(text_element(&k_flat, k_key, ctx)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .px(px(10.0))
                        .py(px(6.0))
                        .text_size(px(text_size))
                        .line_height(px(line_height))
                        .child(text_element(&v_flat, v_key, ctx)),
                ),
        );
    }

    div()
        .w_full()
        .min_w_0()
        .when(top_margin > 0.0, |element| element.mt(px(top_margin)))
        .rounded(tokens::radius::md())
        .border_1()
        .border_color(ctx.palette.border)
        .overflow_hidden()
        .flex()
        .flex_col()
        .children(rows)
        .into_any_element()
}

/// Only a decoded data URI or a public web URL can be loaded directly.
pub(crate) fn build_img_element(
    url: &str,
    id: SharedString,
    image_scope: Option<&ImageScope>,
) -> gpui::Stateful<gpui::Img> {
    let source: gpui::ImageSource = if let Some(decoded) = decode_data_url(url) {
        decoded.into()
    } else if super::host::public_image(url) {
        url.to_owned().into()
    } else if let (Some(scope), Some(target)) = (image_scope, super::host::file_target(url)) {
        scope.source(target.path)
    } else {
        gpui::ImageSource::from(|_: &mut gpui::Window, _: &mut gpui::App| {
            Some(Err(gpui::ImageCacheError::from(anyhow::anyhow!(
                "Unsupported image URL"
            ))))
        })
    };
    img(source)
        .with_fallback(|| {
            div()
                .child(tr!("files.unavailable_image"))
                .into_any_element()
        })
        .id(id)
}

/// Wrap an image element in a keyboard- and pointer-accessible link trigger
/// when it belongs to a linked image (`[![alt](src)](href)`).
fn wrap_linked_image(
    element: AnyElement,
    id: SharedString,
    item: &ImageItem,
    ctx: &Ctx,
) -> AnyElement {
    let Some(href) = item
        .link
        .as_deref()
        .filter(|h| !h.is_empty() && *h != PENDING_LINK_URL)
    else {
        return element;
    };
    let click_href = href.to_owned();
    let click_handler = ctx.link_handler.clone();
    let label = if item.alt.trim().is_empty() {
        href
    } else {
        item.alt.as_str()
    };
    div()
        .id(id)
        .role(gpui::Role::Link)
        .aria_label(SharedString::from(label.to_owned()))
        .tab_index(0)
        .rounded(tokens::radius::sm())
        .border_1()
        .border_color(gpui::transparent_black())
        .focus_visible(|style| style.border_color(ctx.palette.accent))
        .cursor_pointer()
        .on_click(move |_, window, cx| {
            if let Some(handler) = &click_handler {
                handler(&click_href, window, cx);
            } else if crate::md::host::external(&click_href) {
                cx.open_url(&click_href);
            }
        })
        .child(element)
        .into_any_element()
}

/// An inline or block image. Honors theme-targeted URLs (`#gh-dark-mode-only`,
/// `#gh-light-mode-only`, `<picture>`), explicit HTML `width`/`height`, local
/// relative paths, and wrapping hyperlinks (`[![alt](src)](href)`).
fn render_image(item: &ImageItem, top_margin: f32, ctx: &Ctx) -> AnyElement {
    const MAX_HEIGHT: f32 = 360.0;

    let key = ctx.next_key();
    let Some(resolved_url) = item.resolved_url(ctx.palette.is_dark) else {
        return div().into_any_element();
    };
    let id = SharedString::from(format!("image-{}-{}", key.row, key.index));
    let mut image = build_img_element(resolved_url, id, ctx.image_scope.as_ref())
        .max_w(relative(1.0))
        .max_h(px(item.height.map_or(MAX_HEIGHT, |h| h.clamp(16.0, 640.0))))
        .rounded(tokens::radius::sm())
        .object_fit(gpui::ObjectFit::ScaleDown);
    if let Some(width) = item.width {
        image = image.w(px(width.clamp(16.0, 1200.0)));
    }
    if let Some(height) = item.height {
        image = image.h(px(height.clamp(16.0, 640.0)));
    }
    let link_id = SharedString::from(format!("image-link-{}-{}", key.row, key.index));
    let image_el = wrap_linked_image(image.into_any_element(), link_id, item, ctx);

    div()
        .w_full()
        .min_w_0()
        .when(top_margin > 0.0, |element| element.mt(px(top_margin)))
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(image_el)
        .when(
            !item.alt.trim().is_empty() && item.link.is_none(),
            |element| {
                element.child(
                    div()
                        .text_size(px((ctx.metrics.text_size - 2.0).max(12.5)))
                        .line_height(px(ctx.metrics.line_height - 4.0))
                        .text_color(ctx.palette.ghost)
                        .child(SharedString::from(item.alt.clone())),
                )
            },
        )
        .into_any_element()
}

/// Horizontal wrapping strip for consecutive inline images (e.g. GitHub README badges).
fn render_image_row(images: &[ImageItem], top_margin: f32, ctx: &Ctx) -> AnyElement {
    const MAX_INLINE_HEIGHT: f32 = 240.0;
    let mut children = Vec::with_capacity(images.len());
    for item in images {
        let key = ctx.next_key();
        let Some(resolved_url) = item.resolved_url(ctx.palette.is_dark) else {
            continue;
        };
        let id = SharedString::from(format!("image-{}-{}", key.row, key.index));
        let mut image = build_img_element(resolved_url, id, ctx.image_scope.as_ref())
            .max_h(px(item
                .height
                .map_or(MAX_INLINE_HEIGHT, |h| h.clamp(14.0, 320.0))))
            .rounded(tokens::radius::xs())
            .object_fit(gpui::ObjectFit::ScaleDown);
        if let Some(width) = item.width {
            image = image.w(px(width.clamp(14.0, 640.0)));
        }
        if let Some(height) = item.height {
            image = image.h(px(height.clamp(14.0, 320.0)));
        }
        let link_id = SharedString::from(format!("image-link-{}-{}", key.row, key.index));
        children.push(wrap_linked_image(
            image.into_any_element(),
            link_id,
            item,
            ctx,
        ));
    }
    if children.is_empty() {
        return div().into_any_element();
    }
    div()
        .w_full()
        .min_w_0()
        .when(top_margin > 0.0, |element| element.mt(px(top_margin)))
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(6.0))
        .children(children)
        .into_any_element()
}

const CODE_COPY_FEEDBACK_DURATION: Duration = Duration::from_secs(3);
type CodeCopyFeedback = Rc<RefCell<HashMap<usize, u64>>>;

fn begin_code_copy_feedback(feedback: &CodeCopyFeedback, ordinal: usize) -> u64 {
    let mut feedback = feedback.borrow_mut();
    let generation = feedback
        .get(&ordinal)
        .copied()
        .unwrap_or_default()
        .wrapping_add(1);
    feedback.insert(ordinal, generation);
    generation
}

fn clear_code_copy_feedback(feedback: &CodeCopyFeedback, ordinal: usize, generation: u64) -> bool {
    let mut feedback = feedback.borrow_mut();
    if feedback.get(&ordinal) != Some(&generation) {
        return false;
    }
    feedback.remove(&ordinal);
    true
}

/// Both code and diagram blocks hold a cheap reference to the shaped source.
/// Allocate clipboard text only on activation and invalidate just the owner.
#[derive(IntoElement)]
struct CodeCopyButton {
    id: SharedString,
    ordinal: usize,
    source: SharedString,
    feedback: Option<CodeCopyFeedback>,
}

impl gpui::RenderOnce for CodeCopyButton {
    fn render(self, window: &mut Window, cx: &mut gpui::App) -> impl IntoElement {
        let owner = window.current_view();
        let copied = self
            .feedback
            .as_ref()
            .is_some_and(|state| state.borrow().contains_key(&self.ordinal));
        crate::ui::icon_button(
            self.id,
            if copied {
                "icons/check.svg"
            } else {
                "icons/copy.svg"
            },
            Theme::current(cx),
        )
        .debug_selector(|| "markdown-copy-code".into())
        .when(copied, |button| {
            button.accessibility_label(tr!("common.copy_code"))
        })
        .tooltip(if copied {
            tr!("common.copied")
        } else {
            tr!("common.copy_code")
        })
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            cx.write_to_clipboard(ClipboardItem::new_string(self.source.to_string()));
            let Some(feedback) = self.feedback.clone() else {
                return;
            };
            let ordinal = self.ordinal;
            let generation = begin_code_copy_feedback(&feedback, ordinal);
            cx.notify(owner);
            cx.spawn(async move |cx| {
                cx.background_executor()
                    .timer(CODE_COPY_FEEDBACK_DURATION)
                    .await;
                if clear_code_copy_feedback(&feedback, ordinal, generation) {
                    cx.update(|cx| cx.notify(owner));
                }
            })
            .detach();
        })
    }
}

/// Decode a `data:` image URL. Shared with the transcript's tool-output images.
pub fn decode_data_url(url: &str) -> Option<std::sync::Arc<gpui::Image>> {
    use base64::Engine as _;

    let (header, encoded) = url.split_once(',')?;
    let mime_type = header.strip_prefix("data:")?.split(';').next()?;
    let format = gpui::ImageFormat::from_mime_type(mime_type)?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    (!bytes.is_empty()).then(|| std::sync::Arc::new(gpui::Image::from_bytes(format, bytes)))
}

/// Native vector-rasterized Mermaid diagram canvas backed by [`super::mermaid`].
///
/// Requests async background layout + SVG rasterization without blocking the UI
/// thread. While pending, streaming, or if the diagram has invalid syntax,
/// transparently falls back to `fallback_code` so the card is never blank.
#[derive(IntoElement)]
struct MermaidDiagramElement {
    id: SharedString,
    source: std::sync::Arc<str>,
    is_dark: bool,
    defer_render: bool,
    fallback_code: AnyElement,
    accent: Hsla,
}

impl gpui::RenderOnce for MermaidDiagramElement {
    fn render(self, window: &mut Window, cx: &mut gpui::App) -> impl IntoElement {
        if self.defer_render {
            return self.fallback_code;
        }
        let key = mermaid::Key::new(self.source, self.is_dark, window.scale_factor());
        let mermaid::Lookup::Ready(rendered) = mermaid::request(&key, window.current_view(), cx)
        else {
            return self.fallback_code;
        };

        let aspect = rendered.width / rendered.height;
        let image = rendered.image.clone();
        div()
            .w_full()
            .flex()
            .justify_center()
            .child(
                div()
                    .id(self.id)
                    .debug_selector(|| "mermaid-diagram".into())
                    .role(gpui::Role::Button)
                    .aria_label(tr!("mermaid.open_fullscreen"))
                    .tab_index(0)
                    .w_full()
                    .max_w(px(rendered.width.min(560.0 * aspect)))
                    .aspect_ratio(aspect)
                    .relative()
                    .cursor_pointer()
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .focus_visible(|style| style.border_color(self.accent))
                    .tooltip(Tooltip::text(tr!("mermaid.open_fullscreen")))
                    .on_click(move |_, window, cx| {
                        super::mermaid_viewer::open(rendered.clone(), window, cx);
                        cx.stop_propagation();
                    })
                    .child(
                        img(image)
                            .absolute()
                            .inset_0()
                            .size_full()
                            .object_fit(gpui::ObjectFit::Contain),
                    ),
            )
            .into_any_element()
    }
}

fn render_mermaid(source: &str, top_margin: f32, ctx: &Ctx) -> AnyElement {
    let key = ctx.next_key();
    let ordinal = key.index;
    let flat = ctx.flat(ordinal, || {
        let mut code_font = crate::assets::mono_font();
        code_font.weight = FontWeight::NORMAL;
        FlatText {
            text: SharedString::from(source.to_owned()),
            runs: code_runs(source, None, &code_font, ctx.palette),
            links: Vec::new(),
            code_ranges: Vec::new(),
            kbd_ranges: Vec::new(),
            mark_ranges: Vec::new(),
            sup_ranges: Vec::new(),
            sub_ranges: Vec::new(),
            math: None,
            prose_flow: None,
            wrapped_cache: RefCell::new(WrappedTextCache::default()),
        }
    });

    let show_code = ctx
        .cache
        .and_then(|cache| cache.mermaid_show_code.borrow().get(&ordinal).copied())
        .unwrap_or(false);
    let defer_render = ctx
        .cache
        .is_some_and(|cache| cache.streaming && ordinal >= cache.volatile_from);

    let toggle_button = MarkdownToggleButton::Mermaid {
        id: SharedString::from(format!("mermaid-toggle-{}-{ordinal}", key.row)),
        show_code,
    };
    let copy_button = CodeCopyButton {
        id: SharedString::from(format!("copy-mermaid-{}-{ordinal}", key.row)),
        ordinal,
        source: flat.text.clone(),
        feedback: ctx.cache.map(|cache| cache.copied_code_blocks.clone()),
    };

    let code_body = div()
        .w_full()
        .min_w_0()
        .px(px(14.0))
        .py(px(12.0))
        .whitespace_normal()
        .text_size(px(ctx.metrics.code_text_size))
        .line_height(px(ctx.metrics.code_line_height))
        .text_color(ctx.palette.code_text)
        .child(text_element(&flat, key.clone(), ctx))
        .into_any_element();

    let body: AnyElement = if show_code {
        code_body
    } else {
        div()
            .w_full()
            .min_w_0()
            .px(px(12.0))
            .py(px(12.0))
            .child(MermaidDiagramElement {
                id: format!("mermaid-diagram-{}-{ordinal}", key.row).into(),
                accent: ctx.palette.accent,
                source: std::sync::Arc::from(flat.text.as_ref()),
                is_dark: ctx.palette.is_dark,
                defer_render,
                fallback_code: code_body,
            })
            .into_any_element()
    };

    let inner_radius = px(tokens::radius::concentric(tokens::radius::MD, 1.0));
    div()
        .id(SharedString::from(format!(
            "mermaid-block-{}-{}",
            key.row, ordinal
        )))
        .tab_group()
        .tab_stop(false)
        .w_full()
        .min_w_0()
        .when(top_margin > 0.0, |element| element.mt(px(top_margin)))
        .rounded(tokens::radius::md())
        .border_1()
        .border_color(ctx.palette.border)
        .bg(ctx.palette.inset)
        .overflow_hidden()
        .child(
            div()
                .w_full()
                .h(px(34.0))
                .pl(px(14.0))
                .pr(px(6.0))
                .rounded_t(inner_radius)
                .bg(ctx.palette.overlay)
                .flex()
                .items_center()
                .gap(px(4.0))
                .border_b_1()
                .border_color(ctx.palette.border)
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .font_family(MONO_FAMILY)
                        .text_size(px(12.0))
                        .line_height(px(16.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(ctx.palette.tertiary)
                        .child(SharedString::from("mermaid")),
                )
                .child(MarkdownBlockToggle {
                    button: toggle_button,
                    state: ctx.cache.map(|cache| cache.mermaid_show_code.clone()),
                    layout: ctx.cache.map(|cache| cache.block_layout.clone()),
                    ordinal,
                    default_value: false,
                })
                .child(copy_button),
        )
        .child(body)
        .into_any_element()
}

fn render_code_block(language: Option<&str>, code: &str, top_margin: f32, ctx: &Ctx) -> AnyElement {
    let key = ctx.next_key();
    // Tokenizing is the most expensive flatten in the document, so a settled
    // code block is exactly the case the cache exists for.
    let flat = ctx.flat(key.index, || {
        let lang = language.and_then(highlight::lang_for_tag);
        let mut code_font = crate::assets::mono_font();
        code_font.weight = FontWeight::NORMAL;
        FlatText {
            text: SharedString::from(code.to_owned()),
            runs: code_runs(code, lang, &code_font, ctx.palette),
            links: Vec::new(),
            code_ranges: Vec::new(),
            kbd_ranges: Vec::new(),
            mark_ranges: Vec::new(),
            sup_ranges: Vec::new(),
            sub_ranges: Vec::new(),
            math: None,
            prose_flow: None,
            wrapped_cache: RefCell::new(WrappedTextCache::default()),
        }
    });
    let label = language
        .filter(|language| !language.is_empty())
        .map(|language| language.to_ascii_lowercase());
    let copy_button = CodeCopyButton {
        id: SharedString::from(format!("copy-code-{}-{}", key.row, key.index)),
        ordinal: key.index,
        source: flat.text.clone(),
        feedback: ctx.cache.map(|cache| cache.copied_code_blocks.clone()),
    };

    let code_inner_radius = px(crate::ui::tokens::radius::concentric(
        crate::ui::tokens::radius::MD,
        1.0,
    ));
    div()
        .id(SharedString::from(format!(
            "code-block-{}-{}",
            key.row, key.index
        )))
        .tab_group()
        .tab_stop(false)
        .w_full()
        .min_w_0()
        .when(top_margin > 0.0, |element| element.mt(px(top_margin)))
        .rounded(crate::ui::tokens::radius::md())
        .border_1()
        .border_color(ctx.palette.border)
        .bg(ctx.palette.inset)
        .overflow_hidden()
        .child(
            div()
                .w_full()
                .h(px(34.0))
                .pl(px(14.0))
                .pr(px(6.0))
                .rounded_t(code_inner_radius)
                .bg(ctx.palette.overlay)
                .flex()
                .items_center()
                .border_b_1()
                .border_color(ctx.palette.border)
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .font_family(MONO_FAMILY)
                        .text_size(px(12.0))
                        .line_height(px(16.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(ctx.palette.tertiary)
                        .when_some(label, |element, label| {
                            element.child(SharedString::from(label))
                        }),
                )
                .child(copy_button),
        )
        .child(
            div()
                .w_full()
                .min_w_0()
                .px(px(14.0))
                .py(px(12.0))
                .whitespace_normal()
                .text_size(px(ctx.metrics.code_text_size))
                .line_height(px(ctx.metrics.code_line_height))
                .text_color(ctx.palette.code_text)
                .child(text_element(&flat, key, ctx)),
        )
        .into_any_element()
}

/// `TextRun`s that tile `code` exactly, colored by the lexer. Every run shares
/// one font, so the shaped width of a line is identical with or without
/// highlighting — the property that makes coloring safe to defer.
fn code_runs(code: &str, lang: Option<Lang>, code_font: &Font, palette: &Palette) -> Vec<TextRun> {
    let plain = palette.code_text;
    let mut runs: Vec<TextRun> = Vec::new();
    let push = |runs: &mut Vec<TextRun>, len: usize, color: Hsla| {
        if len == 0 {
            return;
        }
        match runs.last_mut() {
            Some(last) if last.color == color => last.len += len,
            _ => runs.push(TextRun {
                len,
                font: code_font.clone(),
                color,
                background_color: None,
                underline: None,
                strikethrough: None,
            }),
        }
    };

    let tokenized = lang.map(|lang| highlight::tokenize(lang, code));
    let lines = code.split('\n').collect::<Vec<_>>();
    for (index, line) in lines.iter().enumerate() {
        let tokens = tokenized
            .as_ref()
            .and_then(|lines| lines.get(index))
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut cursor = 0;
        for token in tokens {
            push(&mut runs, token.range.start.saturating_sub(cursor), plain);
            push(&mut runs, token.range.len(), palette.token(token.class));
            cursor = token.range.end;
        }
        push(&mut runs, line.len().saturating_sub(cursor), plain);
        if index + 1 < lines.len() {
            // The '\n' separator must belong to a run or shaping rejects them.
            push(&mut runs, 1, plain);
        }
    }
    runs
}

/// Viewport-virtualized body for large Markdown tables (`rows.len() >= 24`).
///
/// Cold frame lets Taffy measure all rows once and harvests their heights into
/// [`TableLayoutCache`]; every subsequent scroll frame returns a single fixed-
/// height leaf node in `request_layout` and builds/prepaints/paints ONLY the
/// body rows intersecting `window.content_mask().bounds` (+ overscan, plus any
/// active search target or active drag-selection anchor row).
struct VirtualizedTableBody {
    rows: Rc<Vec<Vec<Vec<InlineRun>>>>,
    row_ordinal_starts: Vec<usize>,
    widths: Vec<f32>,
    align: Vec<TableAlign>,
    flats: Rc<RefCell<HashMap<usize, Rc<FlatText>>>>,
    table_layouts: Rc<RefCell<HashMap<usize, Rc<RefCell<TableLayoutCache>>>>>,
    copied_code_blocks: Rc<RefCell<HashMap<usize, u64>>>,
    details_open: Rc<RefCell<HashMap<usize, bool>>>,
    mermaid_show_code: Rc<RefCell<HashMap<usize, bool>>>,
    block_layout: Rc<RefCell<BlockLayoutCache>>,
    layout_cache: Rc<RefCell<TableLayoutCache>>,
    row: Rc<str>,
    palette: Palette,
    text_color: Hsla,
    metrics: Metrics,
    selection: TranscriptSelection,
    search: Option<SearchHighlights>,
    link_handler: Option<LinkHandler>,
    prompt_tag_handler: Option<PromptTagHandler>,
    image_scope: Option<ImageScope>,
    math_enabled: bool,
    math_menu: Option<ContextMenuHandle>,
}

impl VirtualizedTableBody {
    fn build_row(&self, row_ix: usize) -> AnyElement {
        let ctx = Ctx {
            row: self.row.clone(),
            palette: &self.palette,
            text_color: self.text_color,
            list_depth: 0,
            metrics: self.metrics,
            selection: self.selection.clone(),
            search: self.search.clone(),
            link_handler: self.link_handler.clone(),
            prompt_tag_handler: self.prompt_tag_handler.clone(),
            image_scope: self.image_scope.clone(),
            cache: Some(RenderCache {
                flats: &self.flats,
                table_layouts: &self.table_layouts,
                copied_code_blocks: &self.copied_code_blocks,
                details_open: &self.details_open,
                mermaid_show_code: &self.mermaid_show_code,
                block_layout: &self.block_layout,
                veil: None,
                streaming: false,
                volatile_from: usize::MAX,
            }),
            next_ordinal: Cell::new(self.row_ordinal_starts[row_ix]),
            starts_block: Cell::new(true),
            animate_streaming: false,
            math_enabled: self.math_enabled,
            math_menu: self.math_menu.clone(),
            wrap_math_menu: false,
            now: Instant::now(),
        };
        table_row(
            &self.rows[row_ix],
            &self.widths,
            &self.align,
            &ctx,
            FontWeight::NORMAL,
            row_ix + 1 < self.rows.len(),
            false,
        )
        .into_any_element()
    }

    fn ensure_measured(&self, width: f32, window: &mut Window, cx: &mut gpui::App) -> bool {
        let key = (
            width,
            self.math_enabled,
            self.palette,
            self.metrics,
            self.rows.len(),
        );
        {
            let cache = self.layout_cache.borrow();
            if cache.key == Some(key) && cache.heights.len() == self.rows.len() {
                return false;
            }
        }
        let available = size(
            gpui::AvailableSpace::Definite(px(width)),
            gpui::AvailableSpace::MinContent,
        );
        let mut heights = Vec::with_capacity(self.rows.len());
        for row_ix in 0..self.rows.len() {
            let mut el = self.build_row(row_ix);
            let measured = el.layout_as_root(available, window, cx);
            heights.push(f32::from(measured.height));
        }
        let mut cache = self.layout_cache.borrow_mut();
        cache.key = Some(key);
        cache.heights = heights;
        cache.recompute_prefix();
        true
    }

    fn row_for_ordinal(&self, ordinal: usize) -> Option<usize> {
        let first = *self.row_ordinal_starts.first()?;
        if ordinal < first {
            return None;
        }
        let pos = self
            .row_ordinal_starts
            .partition_point(|&start| start <= ordinal)
            .checked_sub(1)?;
        let row_end = self.row_ordinal_starts[pos] + self.rows[pos].len();
        (ordinal < row_end).then_some(pos)
    }

    fn visible_row_indices(
        &self,
        bounds: Bounds<Pixels>,
        clip: Bounds<Pixels>,
    ) -> (Vec<usize>, Vec<(f32, f32)>) {
        let vis_top = f32::from(clip.top() - bounds.origin.y) - VIRTUALIZE_OVERSCAN_PX;
        let vis_bottom = f32::from(clip.bottom() - bounds.origin.y) + VIRTUALIZE_OVERSCAN_PX;

        let active_search_row = self
            .search
            .as_ref()
            .and_then(|s| s.active.as_ref())
            .and_then(|found| self.row_for_ordinal(found.ordinal));

        let drag_anchor_row = {
            let selection = self.selection.selection.borrow();
            selection.anchor().and_then(|anchor_key| {
                (anchor_key.row == self.row && selection.drag_anchor(anchor_key).is_some())
                    .then(|| self.row_for_ordinal(anchor_key.index))
                    .flatten()
            })
        };

        let cache = self.layout_cache.borrow();
        let count = cache.heights.len();
        let mut lo = 0usize;
        let mut hi = count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if cache.prefix_y[mid] + cache.heights[mid] < vis_top {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let mut start_ix = lo;
        let mut end_ix = cache.prefix_y.partition_point(|&y| y <= vis_bottom);
        if start_ix > end_ix {
            start_ix = end_ix;
        }
        if let Some(anchor_ix) = drag_anchor_row {
            if start_ix == end_ix {
                start_ix = anchor_ix;
                end_ix = anchor_ix + 1;
            } else {
                start_ix = start_ix.min(anchor_ix);
                end_ix = end_ix.max(anchor_ix + 1);
            }
        }
        let mut indices = Vec::with_capacity((end_ix - start_ix) + 1);
        if let Some(active_ix) = active_search_row
            && active_ix < start_ix
        {
            indices.push(active_ix);
        }
        indices.extend(start_ix..end_ix);
        if let Some(active_ix) = active_search_row
            && active_ix >= end_ix
        {
            indices.push(active_ix);
        }
        let positions = indices
            .iter()
            .map(|&ix| (cache.prefix_y[ix], cache.heights[ix]))
            .collect();
        (indices, positions)
    }
}

enum VirtualizedTableLayout {
    Virtualized {
        cached_width: f32,
    },
    Full {
        children: Vec<(AnyElement, gpui::LayoutId)>,
    },
}

impl gpui::Element for VirtualizedTableBody {
    type RequestLayoutState = VirtualizedTableLayout;
    type PrepaintState = Vec<AnyElement>;

    fn id(&self) -> Option<gpui::ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut gpui::App,
    ) -> (gpui::LayoutId, Self::RequestLayoutState) {
        let cached = {
            let cache = self.layout_cache.borrow();
            cache.key.and_then(|(w, math, pal, met, len)| {
                (math == self.math_enabled
                    && pal == self.palette
                    && met == self.metrics
                    && len == self.rows.len()
                    && cache.heights.len() == self.rows.len())
                .then_some((w, cache.total_height))
            })
        };

        if let Some((cached_width, total_height)) = cached {
            let mut style = gpui::Style::default();
            style.size.width = relative(1.0).into();
            style.size.height = px(total_height).into();
            let layout_id = window.request_layout(style, None, cx);
            return (
                layout_id,
                VirtualizedTableLayout::Virtualized { cached_width },
            );
        }

        let mut children = Vec::with_capacity(self.rows.len());
        let mut layout_ids = Vec::with_capacity(self.rows.len());
        for row_ix in 0..self.rows.len() {
            let mut el = self.build_row(row_ix);
            let child_id = el.request_layout(window, cx);
            layout_ids.push(child_id);
            children.push((el, child_id));
        }
        let mut style = gpui::Style::default();
        style.display = gpui::Display::Flex;
        style.flex_direction = gpui::FlexDirection::Column;
        style.size.width = relative(1.0).into();
        let layout_id = window.request_layout(style, layout_ids, cx);
        (layout_id, VirtualizedTableLayout::Full { children })
    }

    fn prepaint(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        layout_state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut gpui::App,
    ) -> Self::PrepaintState {
        let clip = window.content_mask().bounds;
        match layout_state {
            VirtualizedTableLayout::Full { children } => {
                let width = f32::from(bounds.size.width).max(1.0);
                let mut heights = Vec::with_capacity(children.len());
                for (_, child_id) in children.iter() {
                    heights.push(f32::from(window.layout_bounds(*child_id).size.height));
                }
                {
                    let mut cache = self.layout_cache.borrow_mut();
                    cache.key = Some((
                        width,
                        self.math_enabled,
                        self.palette,
                        self.metrics,
                        self.rows.len(),
                    ));
                    cache.heights = heights;
                    cache.recompute_prefix();
                }

                let (to_mount, _) = self.visible_row_indices(bounds, clip);
                let mut mounted = Vec::with_capacity(to_mount.len());
                let mut slots: Vec<Option<AnyElement>> =
                    children.drain(..).map(|(el, _)| Some(el)).collect();
                for row_ix in to_mount {
                    if let Some(mut el) = slots.get_mut(row_ix).and_then(Option::take) {
                        el.prepaint(window, cx);
                        mounted.push(el);
                    }
                }
                mounted
            }
            VirtualizedTableLayout::Virtualized { cached_width } => {
                let width = f32::from(bounds.size.width).max(1.0);
                let mut resized = false;
                if (width - *cached_width).abs() > 0.5 {
                    resized = self.ensure_measured(width, window, cx);
                }

                let (to_mount, cached_positions) = self.visible_row_indices(bounds, clip);
                let item_space = size(
                    gpui::AvailableSpace::Definite(bounds.size.width),
                    gpui::AvailableSpace::MinContent,
                );
                let mut mounted = Vec::with_capacity(to_mount.len());
                let mut height_updates: Vec<(usize, f32)> = Vec::new();
                for (row_ix, (y, cached_h)) in to_mount.into_iter().zip(cached_positions) {
                    let mut el = self.build_row(row_ix);
                    let measured = el.layout_as_root(item_space, window, cx);
                    let measured_h = f32::from(measured.height);
                    if (measured_h - cached_h).abs() > 0.5 {
                        height_updates.push((row_ix, measured_h));
                    }
                    el.prepaint_at(bounds.origin + point(px(0.0), px(y)), window, cx);
                    mounted.push(el);
                }

                if !height_updates.is_empty() {
                    let mut cache = self.layout_cache.borrow_mut();
                    for (row_ix, h) in height_updates {
                        if let Some(slot) = cache.heights.get_mut(row_ix) {
                            *slot = h;
                        }
                    }
                    cache.recompute_prefix();
                    resized = true;
                }
                if resized {
                    cx.notify(window.current_view());
                }

                mounted
            }
        }
    }

    fn paint(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        mounted: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut gpui::App,
    ) {
        for el in mounted {
            el.paint(window, cx);
        }
    }
}

fn render_table(
    header: &[Vec<InlineRun>],
    rows: &[Vec<Vec<InlineRun>>],
    align: &[TableAlign],
    top_margin: f32,
    ctx: &Ctx,
) -> AnyElement {
    let columns = header
        .len()
        .max(rows.iter().map(Vec::len).max().unwrap_or(0));
    if columns == 0 {
        return div().into_any_element();
    }
    let widths = column_widths(header, rows, columns);

    let table_ordinal = ctx.next_ordinal.get();
    let mut table = div()
        .w_full()
        .min_w_0()
        .when(columns < 5 && top_margin > 0.0, |element| {
            element.mt(px(top_margin))
        })
        .when(columns >= 5, |element| {
            element.min_w(px(columns as f32 * 110.0))
        })
        .rounded(crate::ui::tokens::radius::md())
        .border_1()
        .border_color(ctx.palette.border)
        .overflow_hidden()
        .flex()
        .flex_col();

    let table_inner_radius = px(crate::ui::tokens::radius::concentric(
        crate::ui::tokens::radius::MD,
        1.0,
    ));
    if !header.is_empty() {
        table = table.child(
            table_row(
                header,
                &widths,
                align,
                ctx,
                FontWeight::SEMIBOLD,
                !rows.is_empty(),
                true,
            )
            .rounded_t(table_inner_radius)
            .when(rows.is_empty(), |row| row.rounded_b(table_inner_radius))
            .bg(ctx.palette.overlay),
        );
    }
    if rows.len() >= VIRTUALIZE_TABLE_ROW_THRESHOLD
        && let Some(cache) = ctx.cache
    {
        let mut ordinal_cursor = ctx.next_ordinal.get();
        let mut row_ordinal_starts = Vec::with_capacity(rows.len());
        for row in rows {
            row_ordinal_starts.push(ordinal_cursor);
            ordinal_cursor += row.len();
        }
        ctx.next_ordinal.set(ordinal_cursor);
        let layout_cache = cache.table_layout(table_ordinal);
        table = table.child(VirtualizedTableBody {
            rows: Rc::new(rows.to_vec()),
            row_ordinal_starts,
            widths,
            align: align.to_vec(),
            flats: cache.flats.clone(),
            table_layouts: cache.table_layouts.clone(),
            copied_code_blocks: cache.copied_code_blocks.clone(),
            details_open: cache.details_open.clone(),
            mermaid_show_code: cache.mermaid_show_code.clone(),
            block_layout: cache.block_layout.clone(),
            layout_cache,
            row: ctx.row.clone(),
            palette: *ctx.palette,
            text_color: ctx.text_color,
            metrics: ctx.metrics,
            selection: ctx.selection.clone(),
            search: ctx.search.clone(),
            link_handler: ctx.link_handler.clone(),
            prompt_tag_handler: ctx.prompt_tag_handler.clone(),
            image_scope: ctx.image_scope.clone(),
            math_enabled: ctx.math_enabled,
            math_menu: ctx.math_menu.clone(),
        });
    } else {
        for (index, row) in rows.iter().enumerate() {
            table = table.child(table_row(
                row,
                &widths,
                align,
                ctx,
                FontWeight::NORMAL,
                index + 1 < rows.len(),
                false,
            ));
        }
    }
    if columns >= 5 {
        div()
            .id(SharedString::from(format!(
                "md-table-{}-{}",
                ctx.row, table_ordinal
            )))
            .w_full()
            .min_w_0()
            .when(top_margin > 0.0, |element| element.mt(px(top_margin)))
            .overflow_x_scroll()
            .child(table)
            .into_any_element()
    } else {
        table.into_any_element()
    }
}

fn table_row(
    cells: &[Vec<InlineRun>],
    widths: &[f32],
    align: &[TableAlign],
    ctx: &Ctx,
    weight: FontWeight,
    divider: bool,
    is_header: bool,
) -> gpui::Div {
    let mut row = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_start()
        .when(divider, |element| {
            element.border_b_1().border_color(if is_header {
                ctx.palette.border_strong
            } else {
                ctx.palette.border
            })
        });
    for (index, cell) in cells.iter().enumerate() {
        let key = ctx.next_key();
        let flat = ctx.flat(key.index, || {
            flatten(cell, ctx.palette, weight, ctx.text_color)
        });
        let alignment = align.get(index).copied().unwrap_or_default();
        row = row.child(
            div()
                .w(relative(widths.get(index).copied().unwrap_or(0.0)))
                .min_w_0()
                .px(px(12.0))
                .py(px(8.0))
                .text_size(px((ctx.metrics.text_size - 0.5).max(12.5)))
                .line_height(px((ctx.metrics.line_height - 3.0).max(18.0)))
                .map(|element| match alignment {
                    TableAlign::Left => element,
                    TableAlign::Center => element.items_center().text_center(),
                    TableAlign::Right => element.items_end().text_right(),
                })
                .child(text_element(&flat, key, ctx)),
        );
    }
    row
}

fn char_display_width(ch: char) -> f32 {
    if matches!(
        ch as u32,
        0x1100..=0x115F
            | 0x2E80..=0x303E
            | 0x3041..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6B
            | 0xFF01..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x20000..=0x2FA1F
    ) {
        2.0
    } else {
        1.0
    }
}

/// Content-proportional column widths as fractions of the table, floored so a
/// narrow column stays readable.
fn column_widths(
    header: &[Vec<InlineRun>],
    rows: &[Vec<Vec<InlineRun>>],
    columns: usize,
) -> Vec<f32> {
    const MIN_FRACTION_SCALE: f32 = 0.55;

    let mut content = vec![0.0f32; columns];
    let mut note = |index: usize, cell: &Vec<InlineRun>| {
        if let Some(slot) = content.get_mut(index) {
            let length: f32 = cell
                .iter()
                .flat_map(|run| run.text.chars())
                .map(char_display_width)
                .sum();
            *slot = slot.max(length);
        }
    };
    for (index, cell) in header.iter().enumerate() {
        note(index, cell);
    }
    for row in rows {
        for (index, cell) in row.iter().enumerate() {
            note(index, cell);
        }
    }

    let even = 1.0 / columns as f32;
    let floor = even * MIN_FRACTION_SCALE;
    if content.iter().sum::<f32>() <= 0.0 {
        return vec![even; columns];
    }

    // Water-fill rather than clamp-then-renormalise: renormalising after a
    // clamp erodes the very floor it just applied. Each pass pins whatever fell
    // under the floor at exactly the floor and shares the remaining budget
    // among the rest, so the fractions still sum to one and every column clears
    // the floor. Terminates in at most `columns` passes.
    let mut widths = vec![even; columns];
    let mut pinned = vec![false; columns];
    loop {
        let free = (0..columns).filter(|index| !pinned[*index]).count();
        if free == 0 {
            break;
        }
        let budget = 1.0 - floor * (columns - free) as f32;
        let free_content = (0..columns)
            .filter(|index| !pinned[*index])
            .map(|index| content[index])
            .sum::<f32>();
        let mut pinned_any = false;
        for index in 0..columns {
            if pinned[index] {
                continue;
            }
            widths[index] = if free_content > 0.0 {
                budget * content[index] / free_content
            } else {
                budget / free as f32
            };
            if widths[index] < floor {
                widths[index] = floor;
                pinned[index] = true;
                pinned_any = true;
            }
        }
        if !pinned_any {
            break;
        }
    }
    widths
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::md::parser;
    use gpui::TestAppContext;

    fn palette() -> Palette {
        Palette::from_theme(&Theme::dark())
    }

    #[test]
    fn math_search_uses_the_same_source_ranges_and_ordinals_as_selection() {
        let source = "before $x^2$ after\n\n$$x^2$$\n\n| Value |\n| --- |\n| $x^2$ |";
        let (matches, limited) = markdown_search_matches(source, &Regex::new(r"x\^2").unwrap(), 20);
        assert!(!limited);
        assert_eq!(
            matches
                .iter()
                .map(|found| (found.ordinal, found.range.clone()))
                .collect::<Vec<_>>(),
            vec![(0, 7..10), (1 << 16, 0..3), ((2 << 16) + 1, 0..3)]
        );
    }

    fn runs_of(source: &str) -> Vec<InlineRun> {
        match &parser::parse(source).blocks[0].block {
            Block::Paragraph { runs } => runs.clone(),
            other => panic!("expected a paragraph, got {other:?}"),
        }
    }

    /// `StyledText::with_runs` panics unless the runs tile the text exactly.
    fn assert_runs_tile(flat: &FlatText) {
        let total = flat.runs.iter().map(|run| run.len).sum::<usize>();
        assert_eq!(
            total,
            flat.text.len(),
            "runs must tile the text exactly: {:?}",
            flat.text
        );
    }

    #[test]
    fn flattened_runs_tile_the_text_and_carry_styles() {
        let flat = flatten(
            &runs_of("plain **bold** `code` [link](https://example.com) ~~gone~~"),
            &palette(),
            FontWeight::NORMAL,
            palette().text,
        );
        assert_runs_tile(&flat);
        assert_eq!(flat.text.as_ref(), "plain bold code link gone");
        assert_eq!(flat.links.len(), 1);
        assert_eq!(&flat.text[flat.links[0].0.clone()], "link");
        assert_eq!(flat.links[0].1, "https://example.com");
        assert_eq!(flat.code_ranges.len(), 1);
        assert_eq!(&flat.text[flat.code_ranges[0].clone()], "code");
        assert!(
            flat.runs
                .iter()
                .any(|run| run.strikethrough.is_some() && run.len == 4)
        );
        assert!(flat.runs.iter().any(|run| run.underline.is_some()));
    }

    #[test]
    fn a_streaming_link_is_styled_but_not_clickable() {
        let flat = flatten(
            &runs_of(&format!("see [docs]({PENDING_LINK_URL})")),
            &palette(),
            FontWeight::NORMAL,
            palette().text,
        );
        assert_runs_tile(&flat);
        assert!(
            flat.links.is_empty(),
            "the pending sentinel must not register a clickable range"
        );
        assert!(
            flat.runs.iter().any(|run| run.underline.is_some()),
            "but it should still look like a link"
        );
    }

    #[test]
    fn adjacent_code_and_link_runs_merge_into_one_range() {
        let flat = flatten(
            &runs_of("[**a** `b`](https://x) tail"),
            &palette(),
            FontWeight::NORMAL,
            palette().text,
        );
        assert_runs_tile(&flat);
        assert_eq!(flat.links.len(), 1, "one link, not one per styled run");
        assert_eq!(&flat.text[flat.links[0].0.clone()], "a b");
    }

    #[test]
    fn plain_flatten_tiles_and_handles_empty_text() {
        let flat = flatten_plain("hello", MONO_FAMILY, FontWeight::NORMAL, palette().text);
        assert_runs_tile(&flat);
        assert_eq!(flat.runs.len(), 1);

        let empty = flatten_plain("", SANS_FAMILY, FontWeight::NORMAL, palette().text);
        assert_runs_tile(&empty);
        assert!(empty.runs.is_empty());
    }

    #[test]
    fn code_runs_tile_the_block_including_newlines() {
        let code = "fn main() {\n    let x = 1; // c\n}";
        let mut code_font = font(MONO_FAMILY);
        code_font.weight = FontWeight::NORMAL;
        let runs = code_runs(code, Some(Lang::Rust), &code_font, &palette());
        assert_eq!(
            runs.iter().map(|run| run.len).sum::<usize>(),
            code.len(),
            "code runs must tile the whole block, newlines included"
        );
        assert!(runs.len() > 1, "highlighting should produce several runs");

        // Without a language the block is one plain run of the same length.
        let plain = code_runs(code, None, &code_font, &palette());
        assert_eq!(plain.iter().map(|run| run.len).sum::<usize>(), code.len());
        assert_eq!(plain.len(), 1);
    }

    #[test]
    fn code_block_rendering_wraps_without_a_horizontal_scroll() {
        let source = include_str!("render.rs");
        let start = source
            .find("\nfn render_code_block(")
            .expect("code block renderer");
        let body = &source[start + 1..];
        let end = body
            .find("\nfn code_runs(")
            .expect("code block renderer end");
        let body = &body[..end];

        assert!(body.contains(".whitespace_normal()"));
        assert!(!body.contains(".overflow_x_scroll()"));
        assert!(!body.contains(".whitespace_nowrap()"));
    }

    #[gpui::test]
    fn code_copy_uses_the_visible_source_once_per_keyboard_activation(cx: &mut TestAppContext) {
        struct Harness(CodeCopyFeedback);
        impl gpui::Render for Harness {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                CodeCopyButton {
                    id: "code-copy".into(),
                    ordinal: 7,
                    source: "let π = 3.14;".into(),
                    feedback: Some(self.0.clone()),
                }
            }
        }

        cx.update(gpui_component::init);
        let feedback = CodeCopyFeedback::default();
        let (_, cx) = cx.add_window_view(|_, _| Harness(feedback.clone()));
        cx.run_until_parked();
        cx.update(|window, cx| window.focus_next(cx));
        for (key, expected) in [("space", 1), ("enter", 2)] {
            cx.simulate_keystrokes(key);
            cx.simulate_event(gpui::KeyUpEvent {
                keystroke: gpui::Keystroke::parse(key).unwrap(),
            });
            let text = cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
            assert_eq!(text.as_deref(), Some("let π = 3.14;"));
            assert_eq!(feedback.borrow().get(&7), Some(&expected));
        }
    }

    #[test]
    fn copied_code_feedback_resets_after_three_seconds_and_ignores_stale_timers() {
        assert_eq!(CODE_COPY_FEEDBACK_DURATION, Duration::from_secs(3));

        let feedback = Rc::new(RefCell::new(HashMap::new()));
        let first = begin_code_copy_feedback(&feedback, 4);
        let second = begin_code_copy_feedback(&feedback, 4);

        assert!(!clear_code_copy_feedback(&feedback, 4, first));
        assert!(feedback.borrow().contains_key(&4));
        assert!(clear_code_copy_feedback(&feedback, 4, second));
        assert!(!feedback.borrow().contains_key(&4));
    }

    /// A soft-wrap boundary has two caret affinities. GPUI's generic
    /// `position_for_index` resolves it to the preceding row, so selection
    /// geometry must use the wrapped rows themselves or it can skip the first
    /// glyph on every continuation row.
    #[gpui::test]
    fn wrapped_selection_starts_at_each_continuation_row_origin(cx: &mut TestAppContext) {
        struct TestWindow;

        impl gpui::Render for TestWindow {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                div()
            }
        }

        let (_, cx) = cx.add_window_view(|_, _| TestWindow);
        let text: SharedString =
            "one two three four five six seven eight nine ten eleven twelve".into();
        let styled = StyledText::new(text.clone());
        let layout = styled.layout().clone();

        cx.draw(Point::default(), size(px(96.0), px(400.0)), move |_, _| {
            div()
                .w(px(96.0))
                .text_size(px(14.0))
                .line_height(px(20.0))
                .child(styled)
        });

        let rects = range_rects(&layout, &(0..text.len()), 0.0, 0.0);
        assert!(rects.len() >= 3, "fixture must wrap across several rows");
        let left = layout.bounds().left();
        assert!(
            rects.iter().all(|rect| rect.left() == left),
            "a full selection must include each wrapped row's first glyph: {rects:?}"
        );
    }

    /// Highlighting must never change the shaped length of a code block, or a
    /// deferred colorize would reflow the row.
    #[test]
    fn highlighting_never_changes_run_lengths() {
        let code = "const a = `t ${b}`;\n// note\nlet n = 0x1F;";
        let mut code_font = font(MONO_FAMILY);
        code_font.weight = FontWeight::NORMAL;
        let highlighted = code_runs(code, Some(Lang::Script), &code_font, &palette());
        let plain = code_runs(code, None, &code_font, &palette());
        assert_eq!(
            highlighted.iter().map(|run| run.len).sum::<usize>(),
            plain.iter().map(|run| run.len).sum::<usize>()
        );
        assert!(highlighted.iter().all(|run| &run.font == &code_font));
    }

    #[test]
    fn markdown_view_reuses_settled_elements_across_appends() {
        fn stub(label: &str) -> FlatText {
            flatten_plain(
                label.to_owned(),
                SANS_FAMILY,
                FontWeight::NORMAL,
                palette().text,
            )
        }

        let mut view = MarkdownView::new();
        view.set_text("First block.\n\nSecond bl", true);
        // Stand in for a render pass: two blocks, the second still streaming.
        let settled = view.flat(0, || stub("a"));
        let streaming = view.flat(1, || stub("b"));
        view.volatile_from.set(1);

        view.set_text("First block.\n\nSecond block.", true);

        // The settled block is reused by identity — no re-flatten, no alloc.
        let after = view.flat(0, || panic!("a settled block must not be rebuilt"));
        assert!(Rc::ptr_eq(&settled, &after));

        // The block that changed is rebuilt.
        let rebuilt = view.flat(1, || stub("c"));
        assert!(!Rc::ptr_eq(&streaming, &rebuilt));
        assert_eq!(rebuilt.text.as_ref(), "c");
    }

    /// Colors live inside `TextRun`s, so a theme switch has to drop the cache
    /// or the transcript keeps painting the previous palette.
    #[test]
    fn a_style_change_drops_cached_flats() {
        let view = MarkdownView::new();
        let dark = Palette::from_theme(&Theme::dark());
        let light = Palette::from_theme(&Theme::light());

        view.sync_style(&dark, &Metrics::BODY);
        let cached = view.flat(0, || {
            flatten_plain("a", SANS_FAMILY, FontWeight::NORMAL, dark.text)
        });

        view.sync_style(&dark, &Metrics::BODY);
        assert!(
            Rc::ptr_eq(
                &cached,
                &view.flat(0, || panic!("an unchanged style must reuse the cache"))
            ),
            "re-syncing the same style must not invalidate"
        );

        view.sync_style(&light, &Metrics::BODY);
        let relit = view.flat(0, || {
            flatten_plain("a", SANS_FAMILY, FontWeight::NORMAL, light.text)
        });
        assert!(!Rc::ptr_eq(&cached, &relit));
        assert_eq!(relit.runs[0].color, light.text);
    }

    /// Reasoning text goes through the same view as a response, so a plain
    /// prose block must actually produce renderable blocks.
    #[test]
    fn a_view_over_plain_prose_yields_blocks() {
        let mut view = MarkdownView::new();
        view.set_text("Let me check the parser first.", false);
        assert_eq!(view.blocks().count(), 1);

        // Streaming (mended) content too.
        let mut streaming = MarkdownView::new();
        streaming.set_text("Let me check the **parser", true);
        assert_eq!(streaming.blocks().count(), 1);

        // Empty content has nothing to render, which is the only case where
        // the renderer legitimately produces no element.
        let mut empty = MarkdownView::new();
        empty.set_text("", false);
        assert_eq!(empty.blocks().count(), 0);
    }

    #[test]
    fn markdown_view_blocks_swap_in_the_mended_tail() {
        let mut view = MarkdownView::new();
        view.set_text("Settled.\n\nNow **bold", true);
        let bold = view.blocks().any(|block| match block {
            Block::Paragraph { runs } => runs.iter().any(|run| run.style.bold),
            _ => false,
        });
        assert!(bold, "streaming emphasis should be styled");

        // Settled rendering keeps the markers literal.
        view.set_text("Settled.\n\nNow **bold", false);
        let bold = view.blocks().any(|block| match block {
            Block::Paragraph { runs } => runs.iter().any(|run| run.style.bold),
            _ => false,
        });
        assert!(!bold, "a settled response must not invent a closer");
        assert_eq!(view.blocks().count(), 2);
    }

    #[test]
    fn column_widths_are_content_proportional_and_floored() {
        let header = vec![runs_of("id"), runs_of("a much longer description column")];
        let widths = column_widths(&header, &[], 2);
        assert!(widths[1] > widths[0], "wider content gets a wider column");
        // The floor survives the fill, and the fractions still sum to one.
        let floor = 0.55 / 2.0;
        assert!(
            widths.iter().all(|width| *width >= floor - 1e-6),
            "every column keeps its floor: {widths:?}"
        );
        assert!((widths.iter().sum::<f32>() - 1.0).abs() < 1e-4);

        // A column that is merely narrow, not starved, stays proportional.
        let balanced = column_widths(&[runs_of("aaaa"), runs_of("bbbbbb")], &[], 2);
        assert!((balanced[0] - 0.4).abs() < 1e-3, "{balanced:?}");

        // An empty table falls back to even columns.
        let even = column_widths(&[], &[], 3);
        assert!(even.iter().all(|width| (width - 1.0 / 3.0).abs() < 1e-6));

        // CJK cells carry double display weight compared to equal-length ASCII cells.
        let cjk_vs_ascii = column_widths(&[runs_of("abcd"), runs_of("中文测试")], &[], 2);
        assert!(cjk_vs_ascii[1] > cjk_vs_ascii[0], "{cjk_vs_ascii:?}");
    }

    #[test]
    fn heading_spacing_binds_tighter_below_than_above() {
        let para = Block::Paragraph {
            runs: vec![InlineRun {
                text: "body".to_owned(),
                style: Default::default(),
            }],
        };
        for level in 1..=4 {
            let heading = Block::Heading {
                level,
                runs: vec![InlineRun {
                    text: "title".to_owned(),
                    style: Default::default(),
                }],
                id: None,
                align: BlockAlign::Left,
            };
            let above = block_gap_between(&para, &heading, &Metrics::BODY);
            let below = block_gap_between(&heading, &para, &Metrics::BODY);
            assert!(
                above > below,
                "H{level} must separate more from preceding prose ({above}) than following prose ({below})"
            );
        }
    }

    #[test]
    fn bundled_google_sans_and_code_weights_resolve_distinctly() {
        // Tests run off the main thread, where the macOS platform cannot be
        // created; CoreText's text system needs no platform.
        #[cfg(target_os = "macos")]
        let platform_text_system: std::sync::Arc<dyn gpui::PlatformTextSystem> =
            std::sync::Arc::new(gpui_platform_apple::AppleTextSystem::new());
        // Windows headless mode installs NoopTextSystem, which returns the same
        // FontId for every face. Use DirectWrite there, without opening a window.
        #[cfg(not(target_os = "macos"))]
        let platform_text_system =
            gpui_platform::current_platform(!cfg!(target_os = "windows")).text_system();
        let text_system = gpui::TextSystem::new(platform_text_system);
        crate::assets::register_fonts_with(&text_system).expect("bundled fonts should register");

        let mut regular = crate::assets::sans_font();
        let mut semibold = crate::assets::sans_font();
        semibold.weight = FontWeight::SEMIBOLD;
        let mut bold = crate::assets::sans_font();
        bold.weight = FontWeight::BOLD;
        let mut italic = crate::assets::sans_font();
        italic.style = FontStyle::Italic;

        let r_id = text_system.resolve_font(&regular);
        let s_id = text_system.resolve_font(&semibold);
        let b_id = text_system.resolve_font(&bold);
        let i_id = text_system.resolve_font(&italic);
        assert_ne!(r_id, s_id, "Google Sans Regular and SemiBold must differ");
        assert_ne!(s_id, b_id, "Google Sans SemiBold and Bold must differ");
        assert_ne!(r_id, i_id, "Google Sans Regular and Italic must differ");

        regular.weight = FontWeight::MEDIUM;
        assert_ne!(
            r_id,
            text_system.resolve_font(&regular),
            "Google Sans Regular and Medium must differ"
        );

        let code_regular = text_system.resolve_font(&crate::assets::mono_font());
        let mut code_bold = crate::assets::mono_font();
        code_bold.weight = FontWeight::BOLD;
        assert_ne!(
            code_regular,
            text_system.resolve_font(&code_bold),
            "Google Sans Code Regular and Bold must differ"
        );
    }

    #[gpui::test]
    fn settled_long_markdown_virtualizes_blocks_and_reuses_wrapped_code_cache(
        cx: &mut TestAppContext,
    ) {
        struct Harness {
            markdown: MarkdownView,
            selection: TranscriptSelection,
            search: Option<SearchHighlights>,
        }

        impl gpui::Render for Harness {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                let palette = Palette::from_theme(&Theme::dark());
                let mut ctx = Ctx::new(
                    "virtual-doc",
                    &palette,
                    Metrics::BODY,
                    self.selection.clone(),
                );
                if let Some(search) = &self.search {
                    ctx = ctx.with_search_highlights(search.clone());
                }
                div()
                    .w(px(500.0))
                    .h(px(220.0))
                    .overflow_hidden()
                    .child(frame_reset(self.selection.clone()))
                    .children(markdown(&self.markdown, &ctx))
            }
        }

        let mut source = String::new();
        source
            .push_str("```rust\nfn main() {\n    let x = 42;\n    println!(\"{x}\");\n}\n```\n\n");
        for i in 0..35 {
            source.push_str(&format!(
                "Paragraph {i}: 这是第 {i} 段中文正文，用于验证长文档块级虚拟化只挂载视口内可见区块。\n\n"
            ));
        }

        let mut markdown_view = MarkdownView::new();
        markdown_view.set_text(&source, false);
        cx.update(gpui_component::init);
        let (view, cx) = cx.add_window_view(|_, _| Harness {
            markdown: markdown_view,
            selection: TranscriptSelection::default(),
            search: None,
        });
        cx.run_until_parked();

        // Viewport is 220px tall (+160px overscan): far fewer than all 36 blocks should mount.
        let (first_mounted, first_code_block_ptr) = view.read_with(cx, |view, _| {
            let registry = view.selection.registry.borrow();
            let entries = registry.entries();
            let count = entries.len();
            assert!(
                count > 0 && count < 20,
                "virtualized 36-block document in a 220px viewport should mount only visible blocks + overscan, got {count}"
            );
            let TextGeometry::CachedText(geom) = &entries[0].geometry else {
                panic!("settled code block must use CachedWrappedText");
            };
            let block_ptr = geom.0.borrow().as_ref().unwrap().1.clone();
            (count, block_ptr)
        });

        // A second render must reuse the exact same cached WrappedTextBlock without reshaping.
        view.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let registry = view.selection.registry.borrow();
            let entries = registry.entries();
            assert_eq!(entries.len(), first_mounted);
            let TextGeometry::CachedText(geom) = &entries[0].geometry else {
                panic!("settled code block must stay on CachedWrappedText");
            };
            let second_ptr = geom.0.borrow().as_ref().unwrap().1.clone();
            assert!(
                Rc::ptr_eq(&first_code_block_ptr, &second_ptr),
                "settled code block must reuse its cached WrappedTextBlock across frames"
            );
        });

        // An active search match in off-screen block 30 must still be mounted so
        // find-in-page can compute its exact reveal bounds.
        let target_ordinal = block_ordinal_base(30);
        let target = TextSearchMatch {
            ordinal: target_ordinal,
            range: 0..9,
        };
        view.update(cx, |view, cx| {
            view.search = Some(SearchHighlights {
                matches: Rc::new(vec![target.clone()]),
                active: Some(target.clone()),
            });
            cx.notify();
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let entries = view.selection.registry.borrow();
            let found = entries
                .entries()
                .iter()
                .find(|entry| entry.key.index == target_ordinal);
            assert!(
                found.is_some(),
                "off-screen active search block must be mounted for reveal geometry"
            );
            assert!(
                !text_range_bounds(&found.unwrap().geometry, &(0..9)).is_empty(),
                "mounted active search block must report non-empty highlight bounds"
            );
        });
    }

    #[gpui::test]
    fn streaming_long_markdown_virtualizes_blocks_and_preserves_settled_heights(
        cx: &mut TestAppContext,
    ) {
        struct Harness {
            markdown: MarkdownView,
            selection: TranscriptSelection,
        }

        impl gpui::Render for Harness {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                let palette = Palette::from_theme(&Theme::dark());
                let ctx = Ctx::new(
                    "streaming-long-doc",
                    &palette,
                    Metrics::BODY,
                    self.selection.clone(),
                );
                div()
                    .w(px(520.0))
                    .h(px(240.0))
                    .overflow_hidden()
                    .child(frame_reset(self.selection.clone()))
                    .children(markdown(&self.markdown, &ctx))
            }
        }

        let mut source = String::new();
        for i in 0..50 {
            source.push_str(&format!(
                "Paragraph {i}: 这是流式超长输出的第 {i} 段内容。\n\n"
            ));
        }
        source.push_str("```rust\nfn stream_tail() {\n    let a = 1;\n");

        let mut markdown_view = MarkdownView::seeded();
        markdown_view.set_text(&source, true);
        cx.update(gpui_component::init);
        let (view, cx) = cx.add_window_view(|_, _| Harness {
            markdown: markdown_view,
            selection: TranscriptSelection::default(),
        });
        cx.run_until_parked();

        let (initial_mounted, settled_flat_0, cached_heights_before) = view.read_with(cx, |view, _| {
            let count = view.selection.registry.borrow().entries().len();
            assert!(
                count > 0 && count < 22,
                "51-block streaming doc in 240px viewport must only mount visible blocks, got {count}"
            );
            let flat0 = view.markdown.flats.borrow().get(&0).cloned().unwrap();
            let heights = view.markdown.block_layout.borrow().heights.clone();
            assert_eq!(heights.len(), 51);
            (count, flat0, heights)
        });

        // Append more streaming code to the final block: settled heights & flats must survive.
        source.push_str("    let b = a + 2;\n    println!(\"{b}\");\n");
        view.update(cx, |view, cx| {
            view.markdown.set_text(&source, true);
            cx.notify();
        });
        cx.run_until_parked();

        view.read_with(cx, |view, _| {
            let count = view.selection.registry.borrow().entries().len();
            assert_eq!(count, initial_mounted);
            let flat0_after = view.markdown.flats.borrow().get(&0).cloned().unwrap();
            assert!(
                Rc::ptr_eq(&settled_flat_0, &flat0_after),
                "settled block flat must survive streaming tail appends"
            );
            let cache = view.markdown.block_layout.borrow();
            assert_eq!(cache.heights.len(), 51);
            assert_eq!(
                &cache.heights[..49],
                &cached_heights_before[..49],
                "settled block heights must be preserved incrementally across streaming appends"
            );
            assert!(
                cache.heights[50] > cached_heights_before[50],
                "trailing streaming code block height must grow after appending lines"
            );
        });
    }

    #[gpui::test]
    fn large_markdown_table_virtualizes_body_rows_and_preserves_search_ordinals(
        cx: &mut TestAppContext,
    ) {
        struct Harness {
            markdown: MarkdownView,
            selection: TranscriptSelection,
            search: Option<SearchHighlights>,
        }

        impl gpui::Render for Harness {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                let palette = Palette::from_theme(&Theme::dark());
                let mut ctx = Ctx::new(
                    "large-table",
                    &palette,
                    Metrics::BODY,
                    self.selection.clone(),
                );
                if let Some(search) = &self.search {
                    ctx = ctx.with_search_highlights(search.clone());
                }
                div()
                    .w(px(560.0))
                    .h(px(220.0))
                    .overflow_hidden()
                    .child(frame_reset(self.selection.clone()))
                    .children(markdown(&self.markdown, &ctx))
            }
        }

        let mut source =
            String::from("| ID | Name | Status | Notes |\n| --- | --- | --- | --- |\n");
        for i in 0..100 {
            source.push_str(&format!("| {i} | Row-{i} | OK | Detail {i} |\n"));
        }

        let mut markdown_view = MarkdownView::new();
        markdown_view.set_text(&source, false);
        let (view, cx) = cx.add_window_view(|_, _| Harness {
            markdown: markdown_view,
            selection: TranscriptSelection::default(),
            search: None,
        });
        cx.run_until_parked();

        // 1 header row (4 cells) + 100 body rows (400 cells) = 404 total cells.
        // In a 220px viewport (+160px overscan), far fewer than 404 cells should mount.
        view.read_with(cx, |view, _| {
            let count = view.selection.registry.borrow().entries().len();
            assert!(
                count > 4 && count < 100,
                "100-row table in 220px viewport must virtualize body rows, got {count} cells"
            );
        });

        // Search match in body row 85, col 1 ("Row-85"): ordinal = 4 (header) + 85 * 4 + 1 = 345.
        let target_ordinal = 4 + 85 * 4 + 1;
        let target = TextSearchMatch {
            ordinal: target_ordinal,
            range: 0..6,
        };
        view.update(cx, |view, cx| {
            view.search = Some(SearchHighlights {
                matches: Rc::new(vec![target.clone()]),
                active: Some(target.clone()),
            });
            cx.notify();
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let registry = view.selection.registry.borrow();
            let found = registry
                .entries()
                .iter()
                .find(|entry| entry.key.index == target_ordinal);
            assert!(
                found.is_some(),
                "off-screen active search cell in large table must mount for reveal geometry"
            );
            assert_eq!(found.unwrap().text.as_ref(), "Row-85");
            assert!(
                !text_range_bounds(&found.unwrap().geometry, &(0..6)).is_empty(),
                "mounted table search cell must report non-empty bounds"
            );
        });
    }

    #[gpui::test]
    fn full_gfm_suite_renders_and_keeps_search_ordinal_parity(cx: &mut TestAppContext) {
        struct Harness {
            markdown: MarkdownView,
            selection: TranscriptSelection,
        }

        impl gpui::Render for Harness {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                let palette = Palette::from_theme(&Theme::dark());
                let ctx = Ctx::new("gfm-suite", &palette, Metrics::BODY, self.selection.clone());
                div()
                    .w(px(640.0))
                    .h(px(2400.0))
                    .child(frame_reset(self.selection.clone()))
                    .children(markdown(&self.markdown, &ctx))
            }
        }

        let source = "\
---
title: GFM Suite
status: FINDME_FRONTMATTER
---

<div align=\"center\">

# GFM Protocol :rocket:

</div>

Press <kbd>⌘K</kbd>, H<sub>2</sub>O, x<sup>2</sup>, <mark>FINDME_MARK</mark>, <u>underlined</u>, visit www.example.com, footnote[^fn1].

> [!NOTE]
> FINDME_NOTE inside alert.

> [!TIP]
> Helpful tip.

> [!IMPORTANT]
> Crucial detail.

> [!WARNING]
> Warning detail.

> [!CAUTION]
> Caution detail.

- [x] Done tight
- [ ] Todo tight

- [x] Done loose

  Second paragraph

- [ ] Todo loose

<details open>
<summary>FINDME_SUMMARY</summary>

FINDME_DETAILS_BODY

</details>

<dl>
<dt>FINDME_TERM</dt>
<dd>FINDME_DEF</dd>
</dl>

| Feature | Status |
| :--- | ---: |
| Break | Line1<br>FINDME_TABLE |

[^fn1]: FINDME_FOOTNOTE definition body.
";

        let mut markdown_view = MarkdownView::new();
        markdown_view.set_text(source, false);
        let (view, cx) = cx.add_window_view(|_, _| Harness {
            markdown: markdown_view,
            selection: TranscriptSelection::default(),
        });
        cx.run_until_parked();

        let (matches, limited) =
            markdown_search_matches(source, &Regex::new("FINDME_[A-Z_]+").unwrap(), 50);
        assert!(!limited);
        assert_eq!(
            matches.len(),
            9,
            "expected all 9 FINDME markers across frontmatter/mark/alert/details/dl/table/footnote: {matches:?}"
        );

        view.read_with(cx, |view, _| {
            let registry = view.selection.registry.borrow();
            for found in &matches {
                let entry = registry
                    .entries()
                    .iter()
                    .find(|entry| entry.key.index == found.ordinal)
                    .unwrap_or_else(|| {
                        panic!(
                            "missing rendered element for search ordinal {}: {:?}",
                            found.ordinal,
                            registry
                                .entries()
                                .iter()
                                .map(|e| (e.key.index, e.text.as_ref()))
                                .collect::<Vec<_>>()
                        )
                    });
                let slice = &entry.text[found.range.clone()];
                assert!(
                    slice.starts_with("FINDME_"),
                    "ordinal {} mismatch: got {slice:?} in {:?}",
                    found.ordinal,
                    entry.text
                );
            }
        });
    }

    #[gpui::test]
    fn mermaid_source_toggle_switches_between_diagram_and_selectable_code(cx: &mut TestAppContext) {
        struct Harness {
            markdown: MarkdownView,
            selection: TranscriptSelection,
        }

        impl gpui::Render for Harness {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                let palette = Palette::from_theme(&Theme::dark());
                let ctx = Ctx::new(
                    "mermaid-test",
                    &palette,
                    Metrics::BODY,
                    self.selection.clone(),
                );
                div()
                    .w(px(600.0))
                    .h(px(800.0))
                    .child(frame_reset(self.selection.clone()))
                    .children(markdown(&self.markdown, &ctx))
            }
        }

        let valid = "```mermaid\nflowchart LR\n  A[Start] --> B[End]\n```\n\nAfter diagram.";
        let mut view_state = MarkdownView::new();
        let document = format!(
            "{valid}\n\n<details open>\n<summary>Notes</summary>\n\nDiagram notes.\n\n</details>{}",
            "\n\nMore text.".repeat(VIRTUALIZE_BLOCK_THRESHOLD)
        );
        view_state.set_text(&document, false);
        cx.update(gpui_component::init);
        let (view, cx) = cx.add_window_view(|_, _| Harness {
            markdown: view_state,
            selection: TranscriptSelection::default(),
        });
        cx.run_until_parked();

        // Wait briefly for background worker thread to finish rasterizing the SVG.
        let diagram_source: std::sync::Arc<str> = "flowchart LR\n  A[Start] --> B[End]".into();
        let mut ready = false;
        for _ in 0..40 {
            cx.run_until_parked();
            let status = cx.update(|_, cx| {
                let key = mermaid::Key::new(diagram_source.clone(), true, 1.0);
                matches!(
                    mermaid::request(&key, view.entity_id(), cx),
                    mermaid::Lookup::Ready(_)
                )
            });
            if status {
                ready = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            ready,
            "valid mermaid diagram should rasterize on background worker"
        );

        cx.run_until_parked();
        let text_visible = |cx: &gpui::VisualTestContext, text: &str| {
            view.read_with(cx, |view, _| {
                view.selection
                    .registry
                    .borrow()
                    .entries()
                    .iter()
                    .any(|entry| entry.text.as_ref() == text)
            })
        };
        assert!(!text_visible(cx, &diagram_source));
        let copy = cx.debug_bounds("markdown-copy-code").unwrap().center();
        cx.simulate_click(copy, gpui::Modifiers::none());
        let text = cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
        assert_eq!(text.as_deref(), Some(diagram_source.as_ref()));
        assert!(!text_visible(cx, &diagram_source));
        let toggle = cx.debug_bounds("mermaid-toggle").unwrap().center();
        cx.simulate_click(toggle, gpui::Modifiers::none());
        assert!(text_visible(cx, &diagram_source));
        cx.simulate_click(toggle, gpui::Modifiers::none());
        assert!(!text_visible(cx, &diagram_source));

        for (key, expected_source) in [("enter", true), ("space", false)] {
            cx.simulate_keystrokes(key);
            cx.simulate_event(gpui::KeyUpEvent {
                keystroke: gpui::Keystroke::parse(key).unwrap(),
            });
            assert_eq!(text_visible(cx, &diagram_source), expected_source);
        }

        let details = cx.debug_bounds("markdown-details-toggle").unwrap().center();
        assert!(text_visible(cx, "Diagram notes."));
        cx.simulate_click(details, gpui::Modifiers::none());
        assert!(!text_visible(cx, "Diagram notes."));
        cx.simulate_click(details, gpui::Modifiers::none());
        assert!(text_visible(cx, "Diagram notes."));

        // Paragraph after the mermaid block keeps its exact block ordinal.
        view.read_with(cx, |view, _| {
            let registry = view.selection.registry.borrow();
            assert!(
                registry
                    .entries()
                    .iter()
                    .any(|e| e.key.index == block_ordinal_base(1)
                        && e.text.as_ref() == "After diagram."),
                "block after mermaid must preserve its ordinal"
            );
        });
    }
}
