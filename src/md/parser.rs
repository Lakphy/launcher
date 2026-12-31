//! Block-level GitHub Flavored Markdown (GFM) parsing over `pulldown-cmark`.
//!
//! A full parse produces a [`BlockTree`]: top-level blocks paired with their
//! byte ranges in the source. The range start of the second-to-last
//! source-level block is a *stable boundary* — appending to the source cannot
//! change anything before it (see [`IncrementalParser::settled_prefix`] for
//! why the final block alone is not enough) — which is what
//! [`IncrementalParser`] exploits so a streamed delta costs roughly
//! O(delta + last two blocks) instead of O(document).
//!
//! Soundness guard: non-local constructs (link reference definitions
//! `[label]: url`, footnote definitions `[^id]: ...`, cross-block HTML
//! containers `<details>` / `<div align=...>`, and YAML frontmatter) drop back
//! to full reparses so incremental parsing always matches a full parse.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, LazyLock};

use pulldown_cmark::{
    Alignment, BlockQuoteKind, CodeBlockKind, Event, HeadingLevel, LinkType, Options, Parser, Tag,
};
use regex::Regex;

use super::emoji;
use super::html::{
    self, HtmlBlockToken, InlineHtmlAction, classify_inline_html, has_cross_block_html_container,
    parse_html_block,
};
use super::render::PromptTag;

/// GFM §6.5 Extended Autolinks: bare `http://` / `https://` URLs, `www.` URLs,
/// and bare email addresses.
static GFM_AUTOLINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?:https?://[^\s<>"`\\]+|www\.[a-z0-9](?:[a-z0-9_-]*[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9_-]*[a-z0-9])?)+[^\s<>"`\\]*|[a-z0-9.!#$%&'*+/=?^_`{|}~-]+@[a-z0-9](?:[a-z0-9-]*[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]*[a-z0-9])?)+)"#,
    )
    .expect("GFM autolink regex should compile")
});

// ── Tree model ─────────────────────────────────────────────────────────────

/// Inline styling threaded through nested emphasis, links, and safe inline HTML.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct InlineStyle {
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
    /// An indivisible LaTeX expression, kept separate from adjacent math runs.
    pub math: bool,
    pub strikethrough: bool,
    /// Explicit underline from `<u>` or `<ins>`.
    pub underline: bool,
    /// Keyboard keycap styling from `<kbd>`.
    pub kbd: bool,
    /// Highlighted text from `<mark>`.
    pub mark: bool,
    /// Superscript from `<sup>` or footnote reference.
    pub superscript: bool,
    /// Subscript from `<sub>`.
    pub subscript: bool,
    /// Destination URL when inside a link.
    pub link: Option<String>,
    /// Optional tooltip title on a link (`[text](url "title")`).
    pub link_title: Option<String>,
    /// 1-based footnote number when this run is a resolved `[^label]` reference.
    pub footnote_ref: Option<usize>,
    /// Presentation only. The run still contains the original text for search and copy.
    pub(crate) prompt_tag: Option<Arc<PromptTag>>,
}

/// One run of identically styled inline text.
#[derive(Clone, Debug, PartialEq)]
pub struct InlineRun {
    pub text: String,
    pub style: InlineStyle,
}

impl InlineRun {
    pub(crate) fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            style: InlineStyle::default(),
        }
    }
}

/// GFM column alignment. Unspecified renders as `Left`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TableAlign {
    #[default]
    Left,
    Center,
    Right,
}

/// Horizontal block alignment (from `<div align="center">`, `<p align="right">`, `<center>`, `<h1 align="center">`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BlockAlign {
    #[default]
    Left,
    Center,
    Right,
}

/// Official GitHub Alert / Callout kinds (`> [!NOTE]`, etc.).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AlertKind {
    Note,
    Tip,
    Important,
    Warning,
    Caution,
}

impl From<BlockQuoteKind> for AlertKind {
    fn from(kind: BlockQuoteKind) -> Self {
        match kind {
            BlockQuoteKind::Note => Self::Note,
            BlockQuoteKind::Tip => Self::Tip,
            BlockQuoteKind::Important => Self::Important,
            BlockQuoteKind::Warning => Self::Warning,
            BlockQuoteKind::Caution => Self::Caution,
        }
    }
}

/// Metadata for an image (Markdown `![alt](src)`, linked `[![alt](src)](href)`,
/// HTML `<img>`, or theme-aware `<picture>` / `#gh-dark-mode-only`).
#[derive(Clone, Debug, PartialEq)]
pub struct ImageItem {
    pub url: String,
    pub alt: String,
    pub title: Option<String>,
    /// Link destination when the image is wrapped in a hyperlink (`[![...](src)](href)`).
    pub link: Option<String>,
    /// Explicit pixel width from HTML `<img width="...">`.
    pub width: Option<f32>,
    /// Explicit pixel height from HTML `<img height="...">`.
    pub height: Option<f32>,
    /// Theme-specific URL from `<picture><source media="(prefers-color-scheme: dark)">`.
    pub dark_url: Option<String>,
    /// Theme-specific URL from `<picture><source media="(prefers-color-scheme: light)">`.
    pub light_url: Option<String>,
    /// GitHub `#gh-dark-mode-only` (`Some(true)`) or `#gh-light-mode-only` (`Some(false)`).
    pub theme_only: Option<bool>,
}

impl ImageItem {
    pub fn simple(url: impl Into<String>, alt: impl Into<String>) -> Self {
        let raw_url = url.into();
        let (url, theme_only) = split_theme_image_url(&raw_url);
        Self {
            url,
            alt: alt.into(),
            title: None,
            link: None,
            width: None,
            height: None,
            dark_url: None,
            light_url: None,
            theme_only,
        }
    }

    /// Resolve the active URL for the current theme, returning `None` when this
    /// image is restricted to the opposite color scheme (`#gh-*-mode-only`).
    pub fn resolved_url(&self, is_dark: bool) -> Option<&str> {
        if let Some(dark_only) = self.theme_only
            && dark_only != is_dark
        {
            return None;
        }
        if is_dark && let Some(dark) = self.dark_url.as_deref() {
            return Some(dark);
        }
        if !is_dark && let Some(light) = self.light_url.as_deref() {
            return Some(light);
        }
        (!self.url.is_empty()).then_some(self.url.as_str())
    }
}

/// A list item: its blocks plus an optional task-list checkbox state.
#[derive(Clone, Debug, PartialEq)]
pub struct ListItem {
    pub task: Option<bool>,
    pub blocks: Vec<Block>,
}

/// One term + definition(s) entry inside an HTML `<dl>` definition list.
#[derive(Clone, Debug, PartialEq)]
pub struct DefinitionItem {
    pub term: Vec<InlineRun>,
    pub definitions: Vec<Block>,
}

/// One resolved footnote rendered in the document's bottom footnotes section.
#[derive(Clone, Debug, PartialEq)]
pub struct FootnoteItem {
    pub number: usize,
    pub label: String,
    pub blocks: Vec<Block>,
}

/// One piece of inline content. Images and display math interrupt text runs.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum InlinePiece {
    Run(InlineRun),
    Image(ImageItem),
    DisplayMath(String),
}

/// A markdown block. Containers nest.
#[derive(Clone, Debug, PartialEq)]
pub enum Block {
    Paragraph {
        runs: Vec<InlineRun>,
    },
    /// A standalone image. Inline images split their paragraph so the text
    /// before and after keeps its order around them.
    Image(ImageItem),
    /// Two or more consecutive inline images (such as GitHub README badge strips)
    /// rendered side by side in a wrapping horizontal row.
    ImageRow {
        images: Vec<ImageItem>,
    },
    Heading {
        level: u8,
        runs: Vec<InlineRun>,
        /// GitHub-compatible anchor slug (e.g. `"getting-started"`).
        id: Option<String>,
        align: BlockAlign,
    },
    CodeBlock {
        language: Option<String>,
        code: String,
    },
    DisplayMath {
        latex: String,
    },
    /// Fenced ```mermaid diagram rendered natively via pure-Rust SVG + GPUI.
    Mermaid {
        source: String,
    },
    BlockQuote {
        children: Vec<Block>,
    },
    /// GitHub Alert callout (`> [!NOTE]`, `[!TIP]`, `[!IMPORTANT]`, `[!WARNING]`, `[!CAUTION]`).
    Alert {
        kind: AlertKind,
        children: Vec<Block>,
    },
    List {
        /// `Some(n)` for an ordered list starting at `n`.
        ordered_start: Option<u64>,
        items: Vec<ListItem>,
    },
    Table {
        header: Vec<Vec<InlineRun>>,
        rows: Vec<Vec<Vec<InlineRun>>>,
        align: Vec<TableAlign>,
    },
    /// Collapsible `<details><summary>...</summary>...</details>` disclosure.
    Details {
        summary: Vec<InlineRun>,
        open: bool,
        children: Vec<Block>,
    },
    /// Horizontally aligned container (`<div align="center">`, `<center>`, `<p align="right">`).
    Aligned {
        align: BlockAlign,
        children: Vec<Block>,
    },
    /// HTML `<dl><dt>...</dt><dd>...</dd></dl>` definition list.
    DefinitionList {
        items: Vec<DefinitionItem>,
    },
    /// Document-bottom footnotes section, numbered in order of first reference.
    Footnotes {
        items: Vec<FootnoteItem>,
    },
    /// YAML frontmatter key/value table at the top of a document.
    Frontmatter {
        entries: Vec<(String, String)>,
    },
    Rule,
}

/// A top-level block plus its byte range in the source.
#[derive(Clone, Debug, PartialEq)]
pub struct TopBlock {
    pub range: Range<usize>,
    pub block: Block,
}

/// Top-level blocks in document order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BlockTree {
    pub blocks: Vec<TopBlock>,
}

#[cfg(test)]
impl BlockTree {
    pub fn len(&self) -> usize {
        self.blocks.len()
    }
}

// ── Shared helpers ─────────────────────────────────────────────────────────

/// Strip GitHub `#gh-dark-mode-only` / `#gh-light-mode-only` URL fragments.
pub(crate) fn split_theme_image_url(raw: &str) -> (String, Option<bool>) {
    if let Some(stripped) = raw.strip_suffix("#gh-dark-mode-only") {
        (stripped.to_owned(), Some(true))
    } else if let Some(stripped) = raw.strip_suffix("#gh-light-mode-only") {
        (stripped.to_owned(), Some(false))
    } else {
        (raw.to_owned(), None)
    }
}

/// Normalize a link destination URL (e.g., prefixing bare `www.` or email).
pub(crate) fn normalize_link_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with("www.") || trimmed.starts_with("WWW.") {
        format!("http://{trimmed}")
    } else {
        trimmed.to_owned()
    }
}

/// Extract a clean syntax-highlighting language token from a fenced code block
/// info string (e.g. `"rust,no_run"` → `"rust"`, `"ts:src/app.ts"` → `"ts"`,
/// `"python title=\"demo.py\""` → `"python"`).
fn extract_code_language(info: &str) -> Option<String> {
    let first = info.split_whitespace().next()?;
    let lang = first
        .split([',', ':', '{', ';'])
        .next()
        .unwrap_or(first)
        .trim();
    (!lang.is_empty()).then(|| lang.to_owned())
}

/// GitHub-compatible heading slug generator (`github-slugger` rules).
pub fn github_slug(text: &str) -> String {
    let mut slug = String::with_capacity(text.len());
    for ch in text.trim().chars() {
        if ch == ' ' {
            slug.push('-');
        } else if ch == '-' || ch == '_' || ch.is_alphanumeric() {
            for lower in ch.to_lowercase() {
                slug.push(lower);
            }
        }
    }
    slug
}

// ── Full parse ─────────────────────────────────────────────────────────────

fn options() -> Options {
    Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_MATH
        | Options::ENABLE_GFM
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS
}

/// Parse a whole source into a [`BlockTree`], preserving soft line breaks as
/// newlines (conversational / GFM-breaks style).
pub fn parse(source: &str) -> BlockTree {
    parse_with_soft_break_folding(source, false)
}

/// Parse a whole source into a [`BlockTree`]. When `fold_soft_breaks` is true,
/// single newlines inside paragraphs collapse like standard CommonMark
/// documents so 80-column hard-wrapped files (README, docs) reflow smoothly.
pub fn parse_with_soft_break_folding(source: &str, fold_soft_breaks: bool) -> BlockTree {
    parse_source(source, fold_soft_breaks, &[])
}

fn parse_source(source: &str, fold_soft_breaks: bool, prompt_tags: &[Arc<PromptTag>]) -> BlockTree {
    let events = Parser::new_ext(source, options())
        .into_offset_iter()
        .collect::<Vec<_>>();
    let mut cursor = Cursor {
        events: &events,
        prompt_source: (!prompt_tags.is_empty()).then_some(source),
        prompt_tags,
        index: 0,
        fold_soft_breaks,
        footnote_defs: HashMap::new(),
    };

    let mut assembler = TopBlockAssembler::default();
    while let Some((event, range)) = cursor.peek() {
        let range = range.clone();
        match event {
            Event::Rule => {
                cursor.bump();
                assembler.push_block(range, Block::Rule);
            }
            Event::Start(Tag::HtmlBlock) => {
                cursor.bump();
                let raw = consume_html_block(&mut cursor);
                match parse_html_block(&raw) {
                    Some(tokens) => assembler.apply_html_tokens(range, tokens),
                    None => {
                        let text = raw.trim_end_matches('\n').to_owned();
                        if !text.is_empty() {
                            assembler.push_block(
                                range,
                                Block::Paragraph {
                                    runs: vec![InlineRun::plain(text)],
                                },
                            );
                        }
                    }
                }
            }
            Event::Start(Tag::FootnoteDefinition(label)) => {
                let label = label.to_string();
                cursor.bump();
                let body = parse_block_sequence(&mut cursor);
                cursor.footnote_defs.insert(label, body);
            }
            Event::Start(Tag::MetadataBlock(_)) => {
                cursor.bump();
                let raw = consume_raw_text_until_end(&mut cursor);
                if let Some(entries) = parse_yaml_frontmatter(&raw) {
                    assembler.push_block(range, Block::Frontmatter { entries });
                } else {
                    // Not valid YAML key-value frontmatter: degrade gracefully.
                    assembler.push_block(range.clone(), Block::Rule);
                    let trimmed = raw.trim();
                    if !trimmed.is_empty() {
                        assembler.push_block(
                            range.clone(),
                            Block::Paragraph {
                                runs: vec![InlineRun::plain(trimmed)],
                            },
                        );
                    }
                    assembler.push_block(range, Block::Rule);
                }
            }
            Event::Start(_) => {
                for block in parse_started_block(&mut cursor) {
                    assembler.push_block(range.clone(), block);
                }
            }
            // Stray inline events at the top level should not occur; skip them
            // rather than looping forever.
            _ => cursor.bump(),
        }
    }

    let mut blocks = assembler.finish();

    // Assign GitHub-compatible deduplicated heading IDs across the document.
    let mut slug_counts: HashMap<String, usize> = HashMap::new();
    for top in &mut blocks {
        assign_heading_ids(&mut top.block, &mut slug_counts);
    }

    // Resolve footnotes: assign sequential numbers in order of first reference
    // to defined footnotes, update inline footnote reference runs, and append
    // the document-bottom Footnotes section.
    if !cursor.footnote_defs.is_empty() {
        let mut ref_order: Vec<String> = Vec::new();
        let mut ref_numbers: HashMap<String, usize> = HashMap::new();
        for top in &mut blocks {
            resolve_footnote_refs_in_block(
                &mut top.block,
                &cursor.footnote_defs,
                &mut ref_order,
                &mut ref_numbers,
            );
        }
        // Footnote definitions can themselves reference other footnotes; resolve iteratively.
        let mut resolved_items: Vec<FootnoteItem> = Vec::new();
        let mut i = 0;
        while i < ref_order.len() {
            let label = ref_order[i].clone();
            let number = i + 1;
            let mut def_blocks = cursor.footnote_defs.remove(&label).unwrap_or_default();
            for block in &mut def_blocks {
                resolve_footnote_refs_in_block(
                    block,
                    &cursor.footnote_defs,
                    &mut ref_order,
                    &mut ref_numbers,
                );
            }
            resolved_items.push(FootnoteItem {
                number,
                label,
                blocks: def_blocks,
            });
            i += 1;
        }
        if !resolved_items.is_empty() {
            let end = source.len();
            blocks.push(TopBlock {
                range: end..end,
                block: Block::Footnotes {
                    items: resolved_items,
                },
            });
        }
    }

    BlockTree { blocks }
}

fn assign_heading_ids(block: &mut Block, counts: &mut HashMap<String, usize>) {
    match block {
        Block::Heading { runs, id, .. } => {
            if id.is_none() {
                let text = runs.iter().map(|r| r.text.as_str()).collect::<String>();
                let base = github_slug(&text);
                if !base.is_empty() {
                    let count = counts.entry(base.clone()).or_insert(0);
                    let resolved = if *count == 0 {
                        base
                    } else {
                        format!("{base}-{}", *count)
                    };
                    *count += 1;
                    *id = Some(resolved);
                }
            }
        }
        Block::BlockQuote { children }
        | Block::Alert { children, .. }
        | Block::Details { children, .. }
        | Block::Aligned { children, .. } => {
            for child in children {
                assign_heading_ids(child, counts);
            }
        }
        Block::List { items, .. } => {
            for item in items {
                for child in &mut item.blocks {
                    assign_heading_ids(child, counts);
                }
            }
        }
        Block::DefinitionList { items } => {
            for item in items {
                for child in &mut item.definitions {
                    assign_heading_ids(child, counts);
                }
            }
        }
        _ => {}
    }
}

fn resolve_footnote_refs_in_runs(
    runs: &mut [InlineRun],
    defs: &HashMap<String, Vec<Block>>,
    order: &mut Vec<String>,
    numbers: &mut HashMap<String, usize>,
) {
    for run in runs {
        // Placeholder marker encoded by `parse_inline_event` for `Event::FootnoteReference`:
        // `footnote_ref == Some(0)` with `run.text == label`.
        if run.style.footnote_ref == Some(0) {
            let label = run.text.clone();
            if defs.contains_key(&label) || numbers.contains_key(&label) {
                let number = *numbers.entry(label.clone()).or_insert_with(|| {
                    order.push(label);
                    order.len()
                });
                run.style.footnote_ref = Some(number);
                run.style.superscript = true;
                run.text = format!("[{number}]");
            } else {
                // Undefined footnote reference renders literally per GFM spec.
                run.style.footnote_ref = None;
                run.style.superscript = false;
                run.text = format!("[^{label}]");
            }
        }
    }
}

fn resolve_footnote_refs_in_block(
    block: &mut Block,
    defs: &HashMap<String, Vec<Block>>,
    order: &mut Vec<String>,
    numbers: &mut HashMap<String, usize>,
) {
    match block {
        Block::Paragraph { runs } | Block::Heading { runs, .. } => {
            resolve_footnote_refs_in_runs(runs, defs, order, numbers);
        }
        Block::BlockQuote { children }
        | Block::Alert { children, .. }
        | Block::Aligned { children, .. } => {
            for child in children {
                resolve_footnote_refs_in_block(child, defs, order, numbers);
            }
        }
        Block::Details {
            summary, children, ..
        } => {
            resolve_footnote_refs_in_runs(summary, defs, order, numbers);
            for child in children {
                resolve_footnote_refs_in_block(child, defs, order, numbers);
            }
        }
        Block::List { items, .. } => {
            for item in items {
                for child in &mut item.blocks {
                    resolve_footnote_refs_in_block(child, defs, order, numbers);
                }
            }
        }
        Block::Table { header, rows, .. } => {
            for cell in header {
                resolve_footnote_refs_in_runs(cell, defs, order, numbers);
            }
            for row in rows {
                for cell in row {
                    resolve_footnote_refs_in_runs(cell, defs, order, numbers);
                }
            }
        }
        Block::DefinitionList { items } => {
            for item in items {
                resolve_footnote_refs_in_runs(&mut item.term, defs, order, numbers);
                for def in &mut item.definitions {
                    resolve_footnote_refs_in_block(def, defs, order, numbers);
                }
            }
        }
        _ => {}
    }
}

/// Parse simple YAML frontmatter (`key: value` pairs) as displayed in GitHub's
/// rendered document header table.
fn parse_yaml_frontmatter(raw: &str) -> Option<Vec<(String, String)>> {
    let mut entries: Vec<(String, String)> = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if line.starts_with([' ', '\t']) {
            // Indented continuation (list item or multiline scalar): append to previous entry.
            if let Some((_, val)) = entries.last_mut() {
                let piece = trimmed.strip_prefix("- ").unwrap_or(trimmed);
                if !val.is_empty() {
                    val.push_str(", ");
                }
                val.push_str(strip_yaml_quotes(piece));
                continue;
            }
            return None;
        }
        let (key, val) = trimmed.split_once(':')?;
        let key = key.trim();
        if key.is_empty()
            || !key
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'))
        {
            return None;
        }
        entries.push((key.to_owned(), strip_yaml_quotes(val.trim()).to_owned()));
    }
    (!entries.is_empty()).then_some(entries)
}

fn strip_yaml_quotes(s: &str) -> &str {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

// ── Cross-block HTML container assemblers ──────────────────────────────────

enum OpenHtmlContainer {
    Details {
        range: Range<usize>,
        open: bool,
        summary: Option<Vec<InlineRun>>,
        children: Vec<Block>,
    },
    Aligned {
        range: Range<usize>,
        align: BlockAlign,
        children: Vec<Block>,
    },
}

impl OpenHtmlContainer {
    fn into_top_block(self) -> TopBlock {
        match self {
            Self::Details {
                range,
                open,
                summary,
                children,
            } => TopBlock {
                range,
                block: Block::Details {
                    summary: summary.unwrap_or_else(|| vec![InlineRun::plain("Details")]),
                    open,
                    children,
                },
            },
            Self::Aligned {
                range,
                align,
                children,
            } => TopBlock {
                range,
                block: Block::Aligned { align, children },
            },
        }
    }

    fn extend_range(&mut self, end: usize) {
        match self {
            Self::Details { range, .. } | Self::Aligned { range, .. } => {
                range.end = range.end.max(end);
            }
        }
    }

    fn push_child(&mut self, block: Block, end: usize) {
        self.extend_range(end);
        match self {
            Self::Details { children, .. } | Self::Aligned { children, .. } => {
                children.push(block);
            }
        }
    }
}

#[derive(Default)]
struct TopBlockAssembler {
    blocks: Vec<TopBlock>,
    stack: Vec<OpenHtmlContainer>,
}

impl TopBlockAssembler {
    fn push_block(&mut self, range: Range<usize>, block: Block) {
        if let Some(top) = self.stack.last_mut() {
            top.push_child(block, range.end);
        } else {
            self.blocks.push(TopBlock { range, block });
        }
    }

    fn apply_html_tokens(&mut self, range: Range<usize>, tokens: Vec<HtmlBlockToken>) {
        for token in tokens {
            match token {
                HtmlBlockToken::Block(block) => self.push_block(range.clone(), block),
                HtmlBlockToken::DetailsOpen { open, summary } => {
                    self.stack.push(OpenHtmlContainer::Details {
                        range: range.clone(),
                        open,
                        summary,
                        children: Vec::new(),
                    });
                }
                HtmlBlockToken::Summary(runs) => {
                    if let Some(OpenHtmlContainer::Details {
                        summary,
                        range: frame_range,
                        ..
                    }) = self.stack.last_mut()
                    {
                        *summary = Some(runs);
                        frame_range.end = frame_range.end.max(range.end);
                    } else if !runs.is_empty() {
                        self.push_block(range.clone(), Block::Paragraph { runs });
                    }
                }
                HtmlBlockToken::DetailsClose => {
                    if let Some(pos) = self
                        .stack
                        .iter()
                        .rposition(|c| matches!(c, OpenHtmlContainer::Details { .. }))
                    {
                        while self.stack.len() > pos + 1 {
                            let inner = self.stack.pop().unwrap().into_top_block();
                            self.push_block(inner.range, inner.block);
                        }
                        let mut frame = self.stack.pop().unwrap();
                        frame.extend_range(range.end);
                        let built = frame.into_top_block();
                        self.push_block(built.range, built.block);
                    }
                }
                HtmlBlockToken::AlignOpen(align) => {
                    self.stack.push(OpenHtmlContainer::Aligned {
                        range: range.clone(),
                        align,
                        children: Vec::new(),
                    });
                }
                HtmlBlockToken::AlignClose => {
                    if let Some(pos) = self
                        .stack
                        .iter()
                        .rposition(|c| matches!(c, OpenHtmlContainer::Aligned { .. }))
                    {
                        while self.stack.len() > pos + 1 {
                            let inner = self.stack.pop().unwrap().into_top_block();
                            self.push_block(inner.range, inner.block);
                        }
                        let mut frame = self.stack.pop().unwrap();
                        frame.extend_range(range.end);
                        let built = frame.into_top_block();
                        if !matches!(&built.block, Block::Aligned { children, .. } if children.is_empty())
                        {
                            self.push_block(built.range, built.block);
                        }
                    }
                }
            }
        }
    }

    fn finish(mut self) -> Vec<TopBlock> {
        while let Some(frame) = self.stack.pop() {
            let built = frame.into_top_block();
            if let Some(parent) = self.stack.last_mut() {
                parent.push_child(built.block, built.range.end);
            } else {
                self.blocks.push(built);
            }
        }
        self.blocks
    }
}

struct Cursor<'a, 'e> {
    events: &'a [(Event<'e>, Range<usize>)],
    prompt_source: Option<&'a str>,
    prompt_tags: &'a [Arc<PromptTag>],
    index: usize,
    fold_soft_breaks: bool,
    footnote_defs: HashMap<String, Vec<Block>>,
}

impl<'e> Cursor<'_, 'e> {
    fn peek(&self) -> Option<&(Event<'e>, Range<usize>)> {
        self.events.get(self.index)
    }

    fn peek_event(&self) -> Option<&Event<'e>> {
        self.peek().map(|(event, _)| event)
    }

    fn peek_event_at(&self, offset: usize) -> Option<&Event<'e>> {
        self.events.get(self.index + offset).map(|(event, _)| event)
    }

    fn bump(&mut self) {
        self.index += 1;
    }

    fn next_event(&mut self) -> Option<Event<'e>> {
        let event = self.events.get(self.index).map(|(event, _)| event.clone());
        if event.is_some() {
            self.index += 1;
        }
        event
    }

    /// Project sorted, disjoint source ranges before Markdown removes syntax.
    /// A literal path can span several Text events (e.g. `src/[id]/foo_bar.rs`).
    /// Adjacent pieces with the same tag rejoin in `merge_pieces`.
    fn push_text(
        &self,
        pieces: &mut Vec<InlinePiece>,
        text: &str,
        leading_bytes: usize,
        style: InlineStyle,
    ) {
        let mut offset = 0;
        if !self.prompt_tags.is_empty()
            && !style.code
            && !style.kbd
            && !style.mark
            && !style.superscript
            && !style.subscript
            && !style.math
            && style.link.is_none()
        {
            let event = &self.events[self.index - 1].1;
            let start = event.start + leading_bytes;
            let end = start + text.len();
            let first = self
                .prompt_tags
                .partition_point(|tag| tag.range.end <= start);
            for tag in &self.prompt_tags[first..] {
                if tag.range.start >= end {
                    break;
                }
                let from = tag.range.start.saturating_sub(start);
                let to = tag.range.end.min(end).saturating_sub(start);
                if from < offset || from >= to || start + to > event.end {
                    continue;
                }
                let Some(literal) = text.get(from..to) else {
                    continue;
                };
                if offset < from {
                    pieces.push(InlinePiece::Run(InlineRun {
                        text: text[offset..from].to_owned(),
                        style: style.clone(),
                    }));
                }
                pieces.push(InlinePiece::Run(InlineRun {
                    text: literal.to_owned(),
                    style: InlineStyle {
                        prompt_tag: Some(tag.clone()),
                        ..style.clone()
                    },
                }));
                offset = to;
            }
        }
        if offset < text.len() {
            pieces.push(InlinePiece::Run(InlineRun {
                text: text[offset..].to_owned(),
                style,
            }));
        }
    }
}

fn is_block_tag(tag: &Tag) -> bool {
    matches!(
        tag,
        Tag::Paragraph
            | Tag::Heading { .. }
            | Tag::CodeBlock(_)
            | Tag::BlockQuote(_)
            | Tag::List(_)
            | Tag::Item
            | Tag::Table(_)
            | Tag::HtmlBlock
            | Tag::FootnoteDefinition(_)
            | Tag::MetadataBlock(_)
    )
}

fn heading_level(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn consume_html_block(cursor: &mut Cursor) -> String {
    let mut text = String::new();
    loop {
        match cursor.next_event() {
            Some(Event::Html(chunk) | Event::Text(chunk)) => text.push_str(&chunk),
            Some(Event::End(_)) | None => break,
            Some(_) => {}
        }
    }
    text
}

fn consume_raw_text_until_end(cursor: &mut Cursor) -> String {
    let mut text = String::new();
    loop {
        match cursor.next_event() {
            Some(Event::Text(chunk) | Event::Html(chunk)) => text.push_str(&chunk),
            Some(Event::SoftBreak | Event::HardBreak) => text.push('\n'),
            Some(Event::End(_)) | None => break,
            Some(_) => {}
        }
    }
    text
}

/// Consume a `Start(tag)` and everything through its matching `End`. Unknown
/// containers are transparent: their children splice into the parent.
fn parse_started_block(cursor: &mut Cursor) -> Vec<Block> {
    let Some(Event::Start(tag)) = cursor.next_event() else {
        return Vec::new();
    };
    match tag {
        Tag::Paragraph => pieces_into_blocks(parse_inline_container(cursor)),
        Tag::Heading { level, id, .. } => vec![Block::Heading {
            level: heading_level(level),
            runs: pieces_into_runs(parse_inline_container(cursor)),
            id: id.map(|s| s.to_string()),
            align: BlockAlign::Left,
        }],
        Tag::CodeBlock(kind) => {
            let language = match kind {
                CodeBlockKind::Fenced(info) => extract_code_language(&info),
                CodeBlockKind::Indented => None,
            };
            let mut code = String::new();
            loop {
                match cursor.next_event() {
                    Some(Event::Text(text)) => code.push_str(&text),
                    Some(Event::End(_)) | None => break,
                    Some(_) => {}
                }
            }
            // Fenced blocks carry a trailing newline; rendering is per line so
            // the empty final line would otherwise add a phantom row.
            if code.ends_with('\n') {
                code.pop();
            }
            // GitHub supports ```math fenced blocks as display LaTeX math, and
            // ```mermaid fenced blocks as native rendered diagrams.
            if language
                .as_deref()
                .is_some_and(|l| l.eq_ignore_ascii_case("math"))
                && !code.trim().is_empty()
            {
                return vec![Block::DisplayMath { latex: code }];
            }
            if language
                .as_deref()
                .is_some_and(|l| l.eq_ignore_ascii_case("mermaid"))
                && !code.trim().is_empty()
            {
                return vec![Block::Mermaid { source: code }];
            }
            vec![Block::CodeBlock { language, code }]
        }
        Tag::BlockQuote(kind) => {
            let children = parse_block_sequence(cursor);
            match kind {
                Some(alert_kind) => vec![Block::Alert {
                    kind: alert_kind.into(),
                    children,
                }],
                None => vec![Block::BlockQuote { children }],
            }
        }
        Tag::List(ordered_start) => {
            let mut items = Vec::new();
            loop {
                match cursor.peek_event() {
                    Some(Event::Start(Tag::Item)) => {
                        cursor.bump();
                        items.push(parse_list_item(cursor));
                    }
                    Some(Event::End(_)) | None => {
                        cursor.bump();
                        break;
                    }
                    Some(_) => cursor.bump(),
                }
            }
            vec![Block::List {
                ordered_start,
                items,
            }]
        }
        Tag::Table(alignments) => {
            let align = alignments
                .iter()
                .map(|alignment| match alignment {
                    Alignment::Center => TableAlign::Center,
                    Alignment::Right => TableAlign::Right,
                    Alignment::None | Alignment::Left => TableAlign::Left,
                })
                .collect();
            vec![parse_table(cursor, align)]
        }
        Tag::HtmlBlock => {
            let raw = consume_html_block(cursor);
            match parse_html_block(&raw) {
                Some(tokens) => {
                    let mut assembler = TopBlockAssembler::default();
                    assembler.apply_html_tokens(0..0, tokens);
                    assembler
                        .finish()
                        .into_iter()
                        .map(|top| top.block)
                        .collect()
                }
                None => {
                    let text = raw.trim_end_matches('\n').to_owned();
                    if text.is_empty() {
                        Vec::new()
                    } else {
                        vec![Block::Paragraph {
                            runs: vec![InlineRun::plain(text)],
                        }]
                    }
                }
            }
        }
        Tag::FootnoteDefinition(label) => {
            let body = parse_block_sequence(cursor);
            cursor.footnote_defs.insert(label.to_string(), body);
            Vec::new()
        }
        // Transparent containers (and anything a future pulldown-cmark adds).
        _ => parse_block_sequence(cursor),
    }
}

/// Parse a list item, lifting a leading task-list marker out of its content for
/// BOTH tight lists (`Item -> TaskListMarker -> Text`) and loose lists
/// (`Item -> Paragraph -> TaskListMarker -> Text`).
fn parse_list_item(cursor: &mut Cursor) -> ListItem {
    let mut task = match cursor.peek_event() {
        Some(Event::TaskListMarker(checked)) => {
            let checked = *checked;
            cursor.bump();
            Some(checked)
        }
        _ => None,
    };
    let mut blocks = Vec::new();
    if task.is_none()
        && matches!(cursor.peek_event(), Some(Event::Start(Tag::Paragraph)))
        && let Some(Event::TaskListMarker(checked)) = cursor.peek_event_at(1)
    {
        task = Some(*checked);
        // Consume Start(Paragraph) and the lifted TaskListMarker, then parse
        // the rest of that opening paragraph normally.
        cursor.bump();
        cursor.bump();
        blocks.extend(pieces_into_blocks(parse_inline_container(cursor)));
    }
    blocks.extend(parse_block_sequence(cursor));
    ListItem { task, blocks }
}

/// Parse blocks until the container's `End` (which is consumed). Bare inline
/// events — tight list items — accumulate into an implicit paragraph.
fn parse_block_sequence(cursor: &mut Cursor) -> Vec<Block> {
    let mut assembler = TopBlockAssembler::default();
    let mut inline: Vec<InlinePiece> = Vec::new();
    let mut inline_state = InlineHtmlState::default();
    let prompt_source = cursor.prompt_source;

    let flush = |assembler: &mut TopBlockAssembler,
                 inline: &mut Vec<InlinePiece>,
                 inline_state: &mut InlineHtmlState| {
        inline_state.flush_picture(inline);
        if !inline.is_empty() {
            let pieces = merge_source_pieces(std::mem::take(inline), prompt_source);
            for block in pieces_into_blocks(pieces) {
                assembler.push_block(0..0, block);
            }
        }
        inline_state.clear();
    };

    while let Some(event) = cursor.peek_event() {
        match event {
            Event::End(_) => {
                cursor.bump();
                break;
            }
            Event::Start(Tag::HtmlBlock) => {
                flush(&mut assembler, &mut inline, &mut inline_state);
                cursor.bump();
                let raw = consume_html_block(cursor);
                match parse_html_block(&raw) {
                    Some(tokens) => assembler.apply_html_tokens(0..0, tokens),
                    None => {
                        let text = raw.trim_end_matches('\n').to_owned();
                        if !text.is_empty() {
                            assembler.push_block(
                                0..0,
                                Block::Paragraph {
                                    runs: vec![InlineRun::plain(text)],
                                },
                            );
                        }
                    }
                }
            }
            Event::Start(tag) if is_block_tag(tag) => {
                flush(&mut assembler, &mut inline, &mut inline_state);
                for block in parse_started_block(cursor) {
                    assembler.push_block(0..0, block);
                }
            }
            Event::Rule => {
                flush(&mut assembler, &mut inline, &mut inline_state);
                cursor.bump();
                assembler.push_block(0..0, Block::Rule);
            }
            _ => parse_inline_event(
                cursor,
                &mut inline,
                &InlineStyle::default(),
                &mut inline_state,
            ),
        }
    }
    flush(&mut assembler, &mut inline, &mut inline_state);
    assembler
        .finish()
        .into_iter()
        .map(|top| top.block)
        .collect()
}

fn parse_table(cursor: &mut Cursor, align: Vec<TableAlign>) -> Block {
    let mut header = Vec::new();
    let mut rows = Vec::new();
    loop {
        match cursor.peek_event() {
            Some(Event::Start(Tag::TableHead)) => {
                cursor.bump();
                header = parse_table_row(cursor);
            }
            Some(Event::Start(Tag::TableRow)) => {
                cursor.bump();
                rows.push(parse_table_row(cursor));
            }
            Some(Event::End(_)) | None => {
                cursor.bump();
                break;
            }
            Some(_) => cursor.bump(),
        }
    }
    Block::Table {
        header,
        rows,
        align,
    }
}

fn parse_table_row(cursor: &mut Cursor) -> Vec<Vec<InlineRun>> {
    let mut cells = Vec::new();
    loop {
        match cursor.peek_event() {
            Some(Event::Start(Tag::TableCell)) => {
                cursor.bump();
                // A table cell is text; an image degrades to its alt text
                // (preserving any wrapping link!) rather than breaking row geometry.
                cells.push(pieces_into_runs(parse_inline_container(cursor)));
            }
            Some(Event::End(_)) | None => {
                cursor.bump();
                break;
            }
            Some(_) => cursor.bump(),
        }
    }
    cells
}

#[derive(Default)]
struct PictureState {
    dark_url: Option<String>,
    light_url: Option<String>,
    fallback: Option<ImageItem>,
}

#[derive(Default)]
struct InlineHtmlState {
    style_stack: Vec<(String, html::InlineHtmlStyle)>,
    picture: Option<PictureState>,
}

impl InlineHtmlState {
    fn clear(&mut self) {
        self.style_stack.clear();
        self.picture = None;
    }

    fn effective_style(&self, base: &InlineStyle) -> InlineStyle {
        if self.style_stack.is_empty() {
            return base.clone();
        }
        let mut style = base.clone();
        for (_, delta) in &self.style_stack {
            delta.apply(&mut style);
        }
        style
    }

    fn flush_picture(&mut self, pieces: &mut Vec<InlinePiece>) {
        let Some(pic) = self.picture.take() else {
            return;
        };
        let mut item = match pic.fallback {
            Some(img) => img,
            None => {
                let Some(url) = pic.dark_url.clone().or_else(|| pic.light_url.clone()) else {
                    return;
                };
                ImageItem::simple(url, "")
            }
        };
        if pic.dark_url.is_some() {
            item.dark_url = pic.dark_url;
        }
        if pic.light_url.is_some() {
            item.light_url = pic.light_url;
        }
        pieces.push(InlinePiece::Image(item));
    }
}

/// Collect inline pieces until the container's `End` (which is consumed).
fn parse_inline_container(cursor: &mut Cursor) -> Vec<InlinePiece> {
    let mut pieces = Vec::new();
    let mut inline_state = InlineHtmlState::default();
    while let Some(event) = cursor.peek_event() {
        if matches!(event, Event::End(_)) {
            cursor.bump();
            break;
        }
        parse_inline_event(
            cursor,
            &mut pieces,
            &InlineStyle::default(),
            &mut inline_state,
        );
    }
    inline_state.flush_picture(&mut pieces);
    merge_source_pieces(pieces, cursor.prompt_source)
}

/// Split inline pieces into blocks, so images become their own block and the
/// text around them keeps its order. Consecutive images separated only by
/// whitespace (like GitHub README badge rows) group into [`Block::ImageRow`].
pub(crate) fn pieces_into_blocks(pieces: Vec<InlinePiece>) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut runs: Vec<InlineRun> = Vec::new();
    let mut i = 0;

    while i < pieces.len() {
        match &pieces[i] {
            InlinePiece::Run(run) => {
                runs.push(run.clone());
                i += 1;
            }
            InlinePiece::Image(first_img) => {
                if !runs.is_empty() && !runs.iter().all(|r| r.text.trim().is_empty()) {
                    blocks.push(Block::Paragraph {
                        runs: std::mem::take(&mut runs),
                    });
                } else {
                    runs.clear();
                }
                // Group consecutive images separated only by whitespace (badges!).
                let mut row_images = vec![first_img.clone()];
                let mut next = i + 1;
                while next < pieces.len() {
                    match &pieces[next] {
                        InlinePiece::Image(img) => {
                            row_images.push(img.clone());
                            next += 1;
                        }
                        InlinePiece::Run(run)
                            if run.text.trim().is_empty()
                                && matches!(pieces.get(next + 1), Some(InlinePiece::Image(_))) =>
                        {
                            next += 1;
                        }
                        _ => break,
                    }
                }
                if row_images.len() == 1 {
                    blocks.push(Block::Image(row_images.pop().unwrap()));
                } else {
                    blocks.push(Block::ImageRow { images: row_images });
                }
                i = next;
            }
            InlinePiece::DisplayMath(latex) => {
                if !runs.is_empty() {
                    blocks.push(Block::Paragraph {
                        runs: std::mem::take(&mut runs),
                    });
                }
                blocks.push(Block::DisplayMath {
                    latex: latex.clone(),
                });
                i += 1;
            }
        }
    }
    if !runs.is_empty() {
        blocks.push(Block::Paragraph { runs });
    }
    blocks
}

/// Flatten pieces to runs for contexts that cannot host a block-level image.
pub(crate) fn pieces_into_runs(pieces: Vec<InlinePiece>) -> Vec<InlineRun> {
    merge_runs(
        pieces
            .into_iter()
            .map(|piece| match piece {
                InlinePiece::Run(run) => run,
                InlinePiece::Image(img) => InlineRun {
                    text: img.alt,
                    style: InlineStyle {
                        link: img.link,
                        link_title: img.title,
                        ..Default::default()
                    },
                },
                InlinePiece::DisplayMath(text) => InlineRun {
                    text,
                    style: InlineStyle {
                        math: true,
                        ..Default::default()
                    },
                },
            })
            .collect(),
    )
}

/// Consume one inline event, appending its runs with `style` applied. Nested
/// emphasis, links, and inline HTML tags compose cleanly.
fn parse_inline_event(
    cursor: &mut Cursor,
    pieces: &mut Vec<InlinePiece>,
    base_style: &InlineStyle,
    html_state: &mut InlineHtmlState,
) {
    let Some(event) = cursor.next_event() else {
        return;
    };
    let style = html_state.effective_style(base_style);
    match event {
        Event::Text(text) => {
            // GitHub backtick-delimited inline math: $`expr`$
            // When pulldown-cmark splits `$` + Code(expr) + `$...`, recognize it here.
            if text.ends_with('$')
                && !text.ends_with("\\$")
                && matches!(cursor.peek_event(), Some(Event::Code(_)))
                && matches!(
                    cursor.peek_event_at(1),
                    Some(Event::Text(after)) if after.starts_with('$')
                )
            {
                let prefix = &text[..text.len() - 1];
                cursor.push_text(pieces, prefix, 0, style.clone());
                let Some(Event::Code(expr)) = cursor.next_event() else {
                    unreachable!();
                };
                let Some(Event::Text(after)) = cursor.next_event() else {
                    unreachable!();
                };
                let mut math_style = style.clone();
                math_style.math = true;
                pieces.push(InlinePiece::Run(InlineRun {
                    text: expr.into_string(),
                    style: math_style,
                }));
                cursor.push_text(pieces, &after[1..], 1, style);
                return;
            }
            cursor.push_text(pieces, &text, 0, style);
        }
        Event::Code(text) => {
            let mut code_style = style;
            code_style.code = true;
            pieces.push(InlinePiece::Run(InlineRun {
                text: text.to_string(),
                style: code_style,
            }));
        }
        Event::InlineMath(text) => {
            let mut math_style = style;
            math_style.math = true;
            // GitHub also allows $`a + b`$ inline math; if pulldown-cmark captured
            // the backticks inside InlineMath, strip the outer backtick pair.
            let raw = text.as_ref();
            let cleaned = raw
                .strip_prefix('`')
                .and_then(|s| s.strip_suffix('`'))
                .filter(|s| !s.is_empty())
                .unwrap_or(raw);
            pieces.push(InlinePiece::Run(InlineRun {
                text: cleaned.to_owned(),
                style: math_style,
            }));
        }
        Event::DisplayMath(text) => pieces.push(InlinePiece::DisplayMath(text.into_string())),
        Event::SoftBreak => {
            if cursor.fold_soft_breaks {
                let prev_is_cjk = pieces.last().is_some_and(|piece| match piece {
                    InlinePiece::Run(run) => run.text.chars().next_back().is_some_and(is_cjk_char),
                    _ => false,
                });
                let next_is_cjk = match cursor.peek_event() {
                    Some(Event::Text(next)) => next.chars().next().is_some_and(is_cjk_char),
                    _ => false,
                };
                if !(prev_is_cjk && next_is_cjk) {
                    pieces.push(InlinePiece::Run(InlineRun {
                        text: " ".to_owned(),
                        style,
                    }));
                }
            } else {
                pieces.push(InlinePiece::Run(InlineRun {
                    text: "\n".to_owned(),
                    style,
                }));
            }
        }
        Event::HardBreak => pieces.push(InlinePiece::Run(InlineRun {
            text: "\n".to_owned(),
            style,
        })),
        Event::Start(Tag::Image {
            dest_url, title, ..
        }) => {
            // The image's children are its alt text.
            let mut alt_pieces = Vec::new();
            let mut alt_html = InlineHtmlState::default();
            while let Some(event) = cursor.peek_event() {
                if matches!(event, Event::End(_)) {
                    cursor.bump();
                    break;
                }
                parse_inline_event(
                    cursor,
                    &mut alt_pieces,
                    &InlineStyle::default(),
                    &mut alt_html,
                );
            }
            let alt = pieces_into_runs(alt_pieces)
                .into_iter()
                .map(|run| run.text)
                .collect::<String>();
            let title_str = title.to_string();
            let alt = if alt.trim().is_empty() {
                title_str.clone()
            } else {
                alt
            };
            let (url, theme_only) = split_theme_image_url(&dest_url);
            pieces.push(InlinePiece::Image(ImageItem {
                url,
                alt,
                title: (!title_str.trim().is_empty()).then_some(title_str),
                link: style.link.clone(),
                width: None,
                height: None,
                dark_url: None,
                light_url: None,
                theme_only,
            }));
        }
        Event::Start(tag) => {
            let mut nested = base_style.clone();
            match &tag {
                Tag::Emphasis => nested.italic = true,
                Tag::Strong => nested.bold = true,
                Tag::Strikethrough => nested.strikethrough = true,
                Tag::Link {
                    link_type,
                    dest_url,
                    title,
                    ..
                } => {
                    let target = if matches!(link_type, LinkType::Email)
                        && !dest_url.starts_with("mailto:")
                    {
                        format!("mailto:{dest_url}")
                    } else {
                        dest_url.to_string()
                    };
                    nested.link = Some(target);
                    if !title.trim().is_empty() {
                        nested.link_title = Some(title.to_string());
                    }
                }
                _ => {}
            }
            while let Some(event) = cursor.peek_event() {
                if matches!(event, Event::End(_)) {
                    cursor.bump();
                    break;
                }
                parse_inline_event(cursor, pieces, &nested, html_state);
            }
        }
        Event::Html(text) | Event::InlineHtml(text) => {
            match classify_inline_html(&text, style.link.as_deref()) {
                InlineHtmlAction::Ignore => {}
                InlineHtmlAction::Break => {
                    pieces.push(InlinePiece::Run(InlineRun {
                        text: "\n".to_owned(),
                        style,
                    }));
                }
                InlineHtmlAction::StyleOpen { tag, style: delta } => {
                    html_state.style_stack.push((tag, delta));
                }
                InlineHtmlAction::StyleClose(tag) => {
                    if let Some(pos) = html_state
                        .style_stack
                        .iter()
                        .rposition(|(open, _)| open == &tag)
                    {
                        html_state.style_stack.truncate(pos);
                    }
                }
                InlineHtmlAction::Image(item) => {
                    if let Some(pic) = html_state.picture.as_mut() {
                        pic.fallback = Some(item);
                    } else {
                        pieces.push(InlinePiece::Image(item));
                    }
                }
                InlineHtmlAction::PictureOpen => {
                    html_state.picture = Some(PictureState::default());
                }
                InlineHtmlAction::PictureSource {
                    prefers_dark,
                    srcset,
                } => {
                    if let Some(pic) = html_state.picture.as_mut() {
                        match prefers_dark {
                            Some(true) if pic.dark_url.is_none() => pic.dark_url = Some(srcset),
                            Some(false) if pic.light_url.is_none() => pic.light_url = Some(srcset),
                            _ => {}
                        }
                    }
                }
                InlineHtmlAction::PictureClose => {
                    html_state.flush_picture(pieces);
                }
                InlineHtmlAction::Literal => {
                    pieces.push(InlinePiece::Run(InlineRun {
                        text: text.to_string(),
                        style,
                    }));
                }
            }
        }
        Event::FootnoteReference(label) => {
            // Mark as unresolved footnote reference (`Some(0)`) so the post-pass
            // can assign its sequential 1-based number if a definition exists, or
            // restore literal `[^label]` if undefined (GFM spec).
            let mut fn_style = style;
            fn_style.footnote_ref = Some(0);
            fn_style.superscript = true;
            pieces.push(InlinePiece::Run(InlineRun {
                text: label.to_string(),
                style: fn_style,
            }));
        }
        Event::TaskListMarker(checked) => pieces.push(InlinePiece::Run(InlineRun {
            text: if checked { "[x] " } else { "[ ] " }.to_owned(),
            style,
        })),
        Event::End(_) | Event::Rule => {}
    }
}

/// Sentence punctuation, GFM §6.5 trailing characters, unmatched closing
/// delimiters, and trailing HTML entity references are prose around a URL,
/// not part of it. Balanced delimiters remain valid URL characters, as in
/// Wikipedia paths ending in `(disambiguation)`.
fn trimmed_bare_url_end(text: &str, start: usize, candidate_end: usize) -> usize {
    let mut end = candidate_end;
    let mut parens = delimiter_balance(&text[start..end], '(', ')');
    let mut brackets = delimiter_balance(&text[start..end], '[', ']');
    let mut braces = delimiter_balance(&text[start..end], '{', '}');
    loop {
        let slice = &text[start..end];
        // GFM §6.5: strip trailing HTML entity reference (`&amp;`, `&gt;`, etc.).
        if slice.ends_with(';')
            && let Some(amp_pos) = slice.rfind('&')
        {
            let name = &slice[amp_pos + 1..slice.len() - 1];
            if !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric()) {
                end = start + amp_pos;
                continue;
            }
        }
        let Some((offset, last)) = slice.char_indices().next_back() else {
            return start;
        };
        let last_index = start + offset;
        let should_trim = match last {
            '.' | ',' | ':' | ';' | '?' | '!' | '\'' | '*' | '_' | '~' => true,
            ')' if parens < 0 => {
                parens += 1;
                true
            }
            ']' if brackets < 0 => {
                brackets += 1;
                true
            }
            '}' if braces < 0 => {
                braces += 1;
                true
            }
            _ => false,
        };
        if !should_trim {
            return end;
        }
        end = last_index;
    }
}

fn delimiter_balance(text: &str, open: char, close: char) -> i32 {
    text.chars().fold(0, |balance, character| {
        balance + i32::from(character == open) - i32::from(character == close)
    })
}

/// GFM §6.5 domain validation: no underscore allowed in the last two domain segments.
fn is_valid_gfm_domain(domain: &str) -> bool {
    let segments: Vec<&str> = domain.split('.').collect();
    if segments.len() < 2 || segments.iter().any(|s| s.is_empty()) {
        return false;
    }
    let tail = &segments[segments.len() - 2..];
    !tail.iter().any(|seg| seg.contains('_'))
}

/// Coalesce neighbouring runs that share a style, then linkify GFM extended
/// autolinks and expand GitHub emoji shortcodes in ordinary prose runs.
pub(crate) fn merge_pieces(pieces: Vec<InlinePiece>) -> Vec<InlinePiece> {
    let linked = linkify_bare_urls(coalesce_pieces(pieces));
    expand_emoji_pieces(linked)
}

fn coalesce_pieces(pieces: Vec<InlinePiece>) -> Vec<InlinePiece> {
    let mut merged: Vec<InlinePiece> = Vec::with_capacity(pieces.len());
    for piece in pieces {
        match piece {
            InlinePiece::Run(run) if run.text.is_empty() => {}
            InlinePiece::Run(run) => match merged.last_mut() {
                Some(InlinePiece::Run(last))
                    if !run.style.math
                        && run.style.footnote_ref.is_none()
                        && last.style.footnote_ref.is_none()
                        && last.style == run.style =>
                {
                    last.text.push_str(&run.text)
                }
                _ => merged.push(InlinePiece::Run(run)),
            },
            image => merged.push(image),
        }
    }
    merged
}

fn merge_source_pieces(pieces: Vec<InlinePiece>, prompt_source: Option<&str>) -> Vec<InlinePiece> {
    let mut merged = merge_pieces(pieces);
    if let Some(source) = prompt_source {
        let mut removed = false;
        // Links, Markdown delimiters and escapes can split a path or consume
        // bytes. Never substitute a tag for a fragment of the original text.
        for piece in &mut merged {
            if let InlinePiece::Run(run) = piece
                && let Some(tag) = &run.style.prompt_tag
                && (run.style.link.is_some()
                    || source.get(tag.range.clone()) != Some(run.text.as_str()))
            {
                run.style.prompt_tag = None;
                removed = true;
            }
        }
        if removed {
            return coalesce_pieces(merged);
        }
    }
    merged
}

/// Expand GitHub `:shortcode:` emojis in non-code, non-math, non-URL text runs.
fn expand_emoji_pieces(pieces: Vec<InlinePiece>) -> Vec<InlinePiece> {
    pieces
        .into_iter()
        .map(|piece| match piece {
            InlinePiece::Run(mut run)
                if !run.style.code
                    && !run.style.math
                    && !run.style.kbd
                    && run.style.footnote_ref.is_none()
                    && !is_bare_url_text(&run) =>
            {
                if let std::borrow::Cow::Owned(expanded) = emoji::expand_shortcodes(&run.text) {
                    run.text = expanded;
                }
                InlinePiece::Run(run)
            }
            other => other,
        })
        .collect()
}

fn is_bare_url_text(run: &InlineRun) -> bool {
    run.style.link.as_deref().is_some_and(|href| {
        href == run.text
            || href.strip_prefix("mailto:") == Some(run.text.as_str())
            || href.strip_prefix("http://") == Some(run.text.as_str())
    })
}

/// Linkify GFM §6.5 extended autolinks (`http://`, `https://`, `www.`, and
/// bare email addresses) after Markdown has produced and merged its inline runs.
fn linkify_bare_urls(pieces: Vec<InlinePiece>) -> Vec<InlinePiece> {
    let mut linked = Vec::with_capacity(pieces.len());
    for piece in pieces {
        match piece {
            InlinePiece::Run(run)
                if !run.style.code
                    && !run.style.math
                    && !run.style.kbd
                    && run.style.footnote_ref.is_none()
                    && run.style.link.is_none() =>
            {
                push_linkified_run(run, &mut linked);
            }
            piece => linked.push(piece),
        }
    }
    linked
}

fn push_linkified_run(run: InlineRun, pieces: &mut Vec<InlinePiece>) {
    let mut cursor = 0;
    for candidate in GFM_AUTOLINK.find_iter(&run.text) {
        let start = candidate.start();
        // GFM §6.5: autolink must start at beginning of text or after whitespace /
        // opening delimiter `(`, `*`, `_`, `~`, `[`, etc.
        if start > 0 {
            let prev = run.text[..start].chars().next_back().unwrap();
            if prev.is_alphanumeric() || matches!(prev, '/' | '@' | ':') {
                continue;
            }
        }
        let end = trimmed_bare_url_end(&run.text, start, candidate.end());
        if end <= start {
            continue;
        }
        let matched = &run.text[start..end];
        let lower = matched.to_ascii_lowercase();

        let destination = if lower.starts_with("http://") || lower.starts_with("https://") {
            let host_rest = matched.split_once("://").map_or("", |(_, r)| r);
            let host = host_rest
                .split(['/', '?', '#', ':'])
                .next()
                .unwrap_or_default();
            if host.is_empty() {
                continue;
            }
            matched.to_owned()
        } else if lower.starts_with("www.") {
            let domain = matched
                .split(['/', '?', '#', ':'])
                .next()
                .unwrap_or_default();
            if !is_valid_gfm_domain(domain) {
                continue;
            }
            format!("http://{matched}")
        } else if let Some((local, domain)) = matched.split_once('@') {
            if local.is_empty()
                || local.ends_with('.')
                || !is_valid_gfm_domain(domain)
                || domain.ends_with('-')
                || domain.ends_with('_')
            {
                continue;
            }
            format!("mailto:{matched}")
        } else {
            continue;
        };

        if cursor < start {
            pieces.push(InlinePiece::Run(InlineRun {
                text: run.text[cursor..start].to_owned(),
                style: run.style.clone(),
            }));
        }

        let mut link_style = run.style.clone();
        link_style.link = Some(destination);
        pieces.push(InlinePiece::Run(InlineRun {
            text: matched.to_owned(),
            style: link_style,
        }));
        cursor = end;
    }

    if cursor < run.text.len() {
        pieces.push(InlinePiece::Run(InlineRun {
            text: run.text[cursor..].to_owned(),
            style: run.style,
        }));
    }
}

/// Coalesce neighbouring runs that share a style, so shaping sees the fewest
/// possible `TextRun`s.
fn merge_runs(runs: Vec<InlineRun>) -> Vec<InlineRun> {
    let mut merged: Vec<InlineRun> = Vec::with_capacity(runs.len());
    for run in runs {
        if run.text.is_empty() {
            continue;
        }
        match merged.last_mut() {
            Some(last)
                if !run.style.math
                    && run.style.footnote_ref.is_none()
                    && last.style.footnote_ref.is_none()
                    && last.style == run.style =>
            {
                last.text.push_str(&run.text)
            }
            _ => merged.push(run),
        }
    }
    merged
}

fn is_cjk_char(c: char) -> bool {
    matches!(
        c as u32,
        0x3000..=0x303F
            | 0x3040..=0x30FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE4F
            | 0xFF00..=0xFFEF
            | 0x20000..=0x2FA1F
    )
}

// ── Incremental parse ──────────────────────────────────────────────────────

/// Streaming parser over an append-only source.
///
/// Keeps the settled prefix of top-level blocks and reparses only the tail from
/// the last stable boundary. `display_tail` additionally mends hanging inline
/// markers (see [`super::mend`]) so a closing `**` never reflows text that is
/// already on screen.
pub struct IncrementalParser {
    text: String,
    tree: BlockTree,
    /// Blocks before this index are settled: no append can change them.
    stable_prefix: usize,
    /// A link/footnote definition, duplicate-heading/HTML container, or
    /// frontmatter block forces full reparses.
    full_reparse_only: bool,
    /// Collapse single newlines inside paragraphs for document reading surfaces.
    fold_soft_breaks: bool,
}

impl Default for IncrementalParser {
    fn default() -> Self {
        Self::new()
    }
}

impl IncrementalParser {
    pub fn new() -> Self {
        Self {
            text: String::new(),
            tree: BlockTree::default(),
            stable_prefix: 0,
            full_reparse_only: false,
            fold_soft_breaks: false,
        }
    }

    pub fn document() -> Self {
        Self {
            fold_soft_breaks: true,
            ..Self::new()
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn tree(&self) -> &BlockTree {
        &self.tree
    }

    /// Point the parser at `text`. Appends reparse incrementally; any other
    /// change falls back to a full reparse.
    pub fn set_text(&mut self, text: &str) {
        if text == self.text {
            return;
        }
        match text.strip_prefix(self.text.as_str()) {
            Some(delta) if !self.text.is_empty() && !self.full_reparse_only => {
                let delta = delta.to_owned();
                self.append(&delta);
            }
            _ => self.reset(text),
        }
    }

    /// Discard all state and parse `text` from scratch.
    pub fn reset(&mut self, text: &str) {
        self.reset_prompt(text, &[]);
    }

    pub(crate) fn reset_prompt(&mut self, text: &str, tags: &[Arc<PromptTag>]) {
        self.text = text.to_owned();
        self.tree = parse_source(&self.text, self.fold_soft_breaks, tags);
        self.full_reparse_only = !tags.is_empty() || requires_full_reparse(&self.text);
        self.stable_prefix = self.settled_prefix();
    }

    /// Append `delta`, reparsing only from the last stable block boundary.
    pub fn append(&mut self, delta: &str) {
        if delta.is_empty() {
            return;
        }
        if self.full_reparse_only {
            let mut text = std::mem::take(&mut self.text);
            text.push_str(delta);
            self.reset(&text);
            return;
        }

        let boundary = self
            .tree
            .blocks
            .get(self.stable_prefix)
            .map_or(self.text.len(), |block| block.range.start);
        self.text.push_str(delta);
        if requires_full_reparse(&self.text[boundary..]) || has_non_local_construct(delta) {
            let text = std::mem::take(&mut self.text);
            self.reset(&text);
            return;
        }

        let tail = parse_with_soft_break_folding(&self.text[boundary..], self.fold_soft_breaks);
        // If a newly appended heading collides with a settled heading slug,
        // fall back to full reparse so duplicate slug numbering (`-1`, `-2`) matches.
        if has_duplicate_heading_slug(&self.tree.blocks[..self.stable_prefix], &tail.blocks) {
            let text = std::mem::take(&mut self.text);
            self.reset(&text);
            return;
        }
        self.tree.blocks.truncate(self.stable_prefix);
        self.tree
            .blocks
            .extend(tail.blocks.into_iter().map(|mut block| {
                block.range.start += boundary;
                block.range.end += boundary;
                block
            }));
        self.stable_prefix = self.settled_prefix();
    }

    /// Replacement blocks for the final block while streaming, with its hanging
    /// inline markers closed so styling does not flip as the closer arrives.
    /// `None` means the canonical tree already renders correctly.
    pub fn display_tail(&self) -> Option<Vec<TopBlock>> {
        let last = self.tree.blocks.last()?;
        // A code block's content is literal: mending would corrupt it, and a
        // half-typed fence must not be reinterpreted.
        if matches!(
            last.block,
            Block::CodeBlock { .. }
                | Block::DisplayMath { .. }
                | Block::Mermaid { .. }
                | Block::Footnotes { .. }
                | Block::Frontmatter { .. }
        ) {
            return None;
        }
        let mended = super::mend::close_hanging(&self.text[last.range.start..])?;
        let offset = last.range.start;
        Some(
            parse_with_soft_break_folding(&mended, self.fold_soft_breaks)
                .blocks
                .into_iter()
                .map(|mut block| {
                    block.range.start += offset;
                    block.range.end = (block.range.end + offset).min(self.text.len());
                    block
                })
                .collect(),
        )
    }

    #[cfg(test)]
    pub fn display_tree(&self) -> BlockTree {
        let Some(tail) = self.display_tail() else {
            return self.tree.clone();
        };
        let mut blocks = self.tree.blocks[..self.display_tail_start()].to_vec();
        blocks.extend(tail);
        BlockTree { blocks }
    }

    pub fn display_tail_start(&self) -> usize {
        let Some(last) = self.tree.blocks.last() else {
            return 0;
        };
        self.tree
            .blocks
            .partition_point(|block| block.range.start < last.range.start)
    }

    fn settled_prefix(&self) -> usize {
        let blocks = &self.tree.blocks;
        let mut index = blocks.len();
        for _ in 0..2 {
            let Some(group_start) = index.checked_sub(1).map(|last| blocks[last].range.start)
            else {
                break;
            };
            while index > 0 && blocks[index - 1].range.start == group_start {
                index -= 1;
            }
        }
        index
    }
}

fn collect_heading_ids<'a>(block: &'a Block, out: &mut Vec<&'a str>) {
    match block {
        Block::Heading { id: Some(id), .. } => out.push(id.as_str()),
        Block::BlockQuote { children }
        | Block::Alert { children, .. }
        | Block::Details { children, .. }
        | Block::Aligned { children, .. } => {
            for child in children {
                collect_heading_ids(child, out);
            }
        }
        Block::List { items, .. } => {
            for item in items {
                for child in &item.blocks {
                    collect_heading_ids(child, out);
                }
            }
        }
        _ => {}
    }
}

fn has_duplicate_heading_slug(settled: &[TopBlock], tail: &[TopBlock]) -> bool {
    let mut tail_ids = Vec::new();
    for top in tail {
        collect_heading_ids(&top.block, &mut tail_ids);
    }
    if tail_ids.is_empty() {
        return false;
    }
    let mut settled_ids = Vec::new();
    for top in settled {
        collect_heading_ids(&top.block, &mut settled_ids);
    }
    tail_ids.iter().any(|id| settled_ids.contains(id))
}

fn requires_full_reparse(text: &str) -> bool {
    has_link_definition(text)
        || has_cross_block_html_container(text)
        || text.starts_with("---\n")
        || text.starts_with("---\r\n")
}

fn has_non_local_construct(delta: &str) -> bool {
    has_link_definition(delta) || has_cross_block_html_container(delta)
}

/// Cheap scan for a link or footnote reference definition (`[label]: url` or
/// `[^id]: ...`), which resolves references anywhere in the document and so
/// breaks locality.
fn has_link_definition(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim_start();
        let Some(rest) = line.strip_prefix('[') else {
            return false;
        };
        rest.find("]:").is_some_and(|end| end > 0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prompt_tag(range: Range<usize>) -> Arc<PromptTag> {
        Arc::new(PromptTag {
            range,
            label: "file.rs".into(),
            tone: crate::theme::TagTone::Mention,
            icon: "icons/file.svg",
            payload: crate::input::HoveredTagPayload::Mention {
                path: "file.rs".into(),
                is_dir: false,
            },
        })
    }

    #[test]
    fn prompt_tags_preserve_markdown_text_and_match_literal_source_offsets() {
        let source = "**看🙂** @src/foo_bar.rs $x$ /docs/图 [1].rs\n请看 @src/foo_bar.rs";
        let mention = "@src/foo_bar.rs";
        let path = "/docs/图 [1].rs";
        let start = source.find(path).unwrap();
        let tags = [
            prompt_tag(start..start + path.len()),
            prompt_tag(source.rfind(mention).unwrap()..source.len()),
        ];
        let mut parser = IncrementalParser::new();
        parser.reset_prompt(source, &tags);
        let block = &parser.tree().blocks[0].block;
        assert_eq!(
            paragraph_text(block),
            paragraph_text(&parse(source).blocks[0].block)
        );
        let Block::Paragraph { runs } = block else {
            panic!()
        };
        let found = runs
            .iter()
            .filter_map(|run| Some((run.text.as_str(), run.style.prompt_tag.as_ref()?)))
            .collect::<Vec<_>>();
        assert_eq!(found, [(path, &tags[0]), (mention, &tags[1])]);
        parser.reset_prompt(source, &[]);
        assert_eq!(parser.tree(), &parse(source));
    }

    #[test]
    fn prompt_tags_skip_links_code_math_and_invalid_boundaries() {
        let source = "图 `@a.rs` [@a.rs](file.md) $@a.rs$ <kbd>@a.rs</kbd>\n\n```\n@a.rs\n```";
        let mut tags = vec![prompt_tag(1..2)];
        tags.extend(
            source
                .match_indices("@a.rs")
                .map(|(i, text)| prompt_tag(i..i + text.len())),
        );
        let mut parser = IncrementalParser::new();
        parser.reset_prompt(source, &tags);
        assert_eq!(parser.tree(), &parse(source));

        let source = "请看 @src/**foo**.rs";
        parser.reset_prompt(
            source,
            &[prompt_tag(source.find('@').unwrap()..source.len())],
        );
        assert_eq!(parser.tree(), &parse(source));
    }

    #[test]
    fn math_keeps_inline_order_styles_and_display_blocks() {
        let tree = parse(r"Before **$a_1$**$b^2$ after $$\frac{1}{2}$$ done");
        let Block::Paragraph { runs } = &tree.blocks[0].block else {
            panic!("{tree:?}")
        };
        let math = runs.iter().filter(|run| run.style.math).collect::<Vec<_>>();
        assert_eq!(math.len(), 2);
        assert_eq!(math[0].text, "a_1");
        assert!(math[0].style.bold);
        assert_eq!(math[1].text, "b^2");
        assert!(
            matches!(&tree.blocks[1].block, Block::DisplayMath { latex } if latex == r"\frac{1}{2}")
        );
        assert_eq!(paragraph_text(&tree.blocks[2].block), " done");
    }

    #[test]
    fn github_fenced_math_and_backtick_inline_math_parse_as_math() {
        let fenced = parse("```math\n\\sum_{i=1}^n i\n```");
        assert!(matches!(
            &fenced.blocks[0].block,
            Block::DisplayMath { latex } if latex == r"\sum_{i=1}^n i"
        ));

        let mermaid = parse("```mermaid\nflowchart LR\n  A --> B\n```");
        assert!(matches!(
            &mermaid.blocks[0].block,
            Block::Mermaid { source } if source == "flowchart LR\n  A --> B"
        ));

        let inline = parse("Price is $5, formula is $`x^2 + 1`$ ok");
        let Block::Paragraph { runs } = &inline.blocks[0].block else {
            panic!("{inline:?}");
        };
        let math_runs: Vec<_> = runs.iter().filter(|r| r.style.math).collect();
        assert_eq!(math_runs.len(), 1, "runs: {runs:?}");
        assert_eq!(math_runs[0].text, "x^2 + 1");
    }

    #[test]
    fn math_is_literal_in_code_escapes_and_unclosed_delimiters() {
        for source in [r"`$a_1$`", r"\$a_1\$", r"unfinished $\frac{a}{b}"] {
            let tree = parse(source);
            let Block::Paragraph { runs } = &tree.blocks[0].block else {
                panic!("{tree:?}")
            };
            assert!(runs.iter().all(|run| !run.style.math), "{source}");
        }
        let tree = parse("```latex\n$$x^2$$\n```");
        assert!(
            matches!(&tree.blocks[0].block, Block::CodeBlock { code, .. } if code == "$$x^2$$")
        );
    }

    #[test]
    fn math_works_in_lists_quotes_headings_and_tables_without_linkifying_tex() {
        let tree = parse("# $x$\n\n> $y$\n\n- $z$\n\n| Value |\n| --- |\n| $x^2$ |\n");
        assert!(matches!(&tree.blocks[0].block, Block::Heading { runs, .. } if runs[0].style.math));
        let Block::Table { rows, .. } = &tree.blocks[3].block else {
            panic!("{tree:?}")
        };
        assert!(rows[0][0][0].style.math);
        let tree = parse(r"$\text{https://example.com}$");
        let Block::Paragraph { runs } = &tree.blocks[0].block else {
            panic!()
        };
        assert_eq!(runs.len(), 1);
        assert!(runs[0].style.math && runs[0].style.link.is_none());
    }

    #[test]
    fn streamed_math_matches_full_parse_at_every_character_boundary() {
        for source in [
            "Intro\n\nBefore $x_1$ and $y$ after\n\n$$\n\\frac{a}{b}\n$$\n\nDone",
            "- Before $$x$$ after\n- Next $y$\n",
            "before $$x$$ after **bold**",
        ] {
            let mut parser = IncrementalParser::new();
            for ch in source.chars() {
                parser.append(&ch.to_string());
                assert_eq!(parser.tree(), &parse(parser.text()), "{}", parser.text());
            }
        }
    }

    #[test]
    fn mended_math_does_not_duplicate_a_split_paragraph_or_edit_tex() {
        let mut parser = IncrementalParser::new();
        parser.set_text("before $$x$$ after **bold");
        assert_eq!(parser.display_tree().blocks.len(), 3);
        for source in [
            r"$[x]_1$",
            r"$$\left[x\right]_1$$",
            r"$a*b$",
            r"$\frac{a_1}{b}",
        ] {
            parser.set_text(source);
            assert_eq!(parser.display_tree(), *parser.tree(), "{source}");
        }
    }

    fn paragraph_text(block: &Block) -> String {
        match block {
            Block::Paragraph { runs } | Block::Heading { runs, .. } => {
                runs.iter().map(|run| run.text.as_str()).collect()
            }
            _ => panic!("expected a text block, got {block:?}"),
        }
    }

    #[test]
    fn parses_top_level_blocks_with_source_ranges() {
        let source = "# Title\n\nBody text.\n\n```rust\nfn main() {}\n```\n";
        let tree = parse(source);

        assert_eq!(tree.len(), 3);
        assert!(matches!(
            tree.blocks[0].block,
            Block::Heading {
                level: 1,
                ref id,
                ..
            } if id.as_deref() == Some("title")
        ));
        assert_eq!(paragraph_text(&tree.blocks[0].block), "Title");
        assert_eq!(paragraph_text(&tree.blocks[1].block), "Body text.");
        assert_eq!(
            tree.blocks[2].block,
            Block::CodeBlock {
                language: Some("rust".into()),
                code: "fn main() {}".into(),
            }
        );
        // Ranges point back into the source and are ascending.
        assert!(tree.blocks[0].range.start < tree.blocks[1].range.start);
        assert_eq!(&source[tree.blocks[1].range.clone()].trim(), &"Body text.");
    }

    #[test]
    fn inline_styles_nest_and_merge() {
        let tree = parse("plain **bold `code`** and *italic* [link](https://example.com)");
        let Block::Paragraph { runs } = &tree.blocks[0].block else {
            panic!("expected a paragraph");
        };

        let bold_code = runs
            .iter()
            .find(|run| run.style.bold && run.style.code)
            .expect("bold inline code should keep both styles");
        assert_eq!(bold_code.text, "code");

        let italic = runs
            .iter()
            .find(|run| run.style.italic)
            .expect("italic run");
        assert_eq!(italic.text, "italic");

        let link = runs
            .iter()
            .find(|run| run.style.link.is_some())
            .expect("link run");
        assert_eq!(link.text, "link");
        assert_eq!(link.style.link.as_deref(), Some("https://example.com"));

        // Adjacent identically styled runs are coalesced.
        assert_eq!(runs[0].text, "plain ");
    }

    #[test]
    fn bare_web_urls_become_links_without_swallowing_prose_punctuation() {
        let tree = parse(
            "See https://example.com/docs?q=one, then \
             (https://en.wikipedia.org/wiki/Rust_(programming_language)).",
        );
        let Block::Paragraph { runs } = &tree.blocks[0].block else {
            panic!("expected a paragraph");
        };
        let links = runs
            .iter()
            .filter_map(|run| {
                run.style
                    .link
                    .as_deref()
                    .map(|target| (run.text.as_str(), target))
            })
            .collect::<Vec<_>>();

        assert_eq!(
            links,
            vec![
                (
                    "https://example.com/docs?q=one",
                    "https://example.com/docs?q=one"
                ),
                (
                    "https://en.wikipedia.org/wiki/Rust_(programming_language)",
                    "https://en.wikipedia.org/wiki/Rust_(programming_language)"
                ),
            ]
        );
        assert_eq!(
            paragraph_text(&tree.blocks[0].block),
            "See https://example.com/docs?q=one, then \
             (https://en.wikipedia.org/wiki/Rust_(programming_language))."
        );
    }

    #[test]
    fn gfm_extended_autolinks_cover_www_and_email() {
        let tree = parse("Visit www.example.com/path. Email dev@example.com or <hi@test.org>.");
        let Block::Paragraph { runs } = &tree.blocks[0].block else {
            panic!("expected paragraph");
        };
        let links: Vec<_> = runs
            .iter()
            .filter_map(|r| r.style.link.as_deref().map(|u| (r.text.as_str(), u)))
            .collect();
        assert_eq!(
            links,
            vec![
                ("www.example.com/path", "http://www.example.com/path"),
                ("dev@example.com", "mailto:dev@example.com"),
                ("hi@test.org", "mailto:hi@test.org"),
            ]
        );
    }

    #[test]
    fn explicit_links_and_inline_code_are_not_relinkified() {
        let tree = parse(
            "[docs at https://example.com](https://launcher.gg) and `https://example.com/code`",
        );
        let Block::Paragraph { runs } = &tree.blocks[0].block else {
            panic!("expected a paragraph");
        };

        assert!(runs.iter().any(|run| {
            run.text == "docs at https://example.com"
                && run.style.link.as_deref() == Some("https://launcher.gg")
        }));
        assert!(runs.iter().any(|run| {
            run.text == "https://example.com/code" && run.style.code && run.style.link.is_none()
        }));
    }

    #[test]
    fn task_list_markers_lift_out_of_both_tight_and_loose_items() {
        let tight = parse("- [x] done\n- [ ] pending\n- plain\n");
        let Block::List { items, .. } = &tight.blocks[0].block else {
            panic!("expected a list");
        };
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].task, Some(true));
        assert_eq!(items[1].task, Some(false));
        assert_eq!(items[2].task, None);
        assert_eq!(paragraph_text(&items[0].blocks[0]), "done");
        assert_eq!(paragraph_text(&items[2].blocks[0]), "plain");

        // Loose task list (blank line between items): pulldown-cmark wraps each
        // item's first block in Tag::Paragraph before emitting TaskListMarker.
        let loose = parse("- [x] first item\n\n  continuation\n\n- [ ] second item\n");
        let Block::List { items, .. } = &loose.blocks[0].block else {
            panic!("expected a loose list");
        };
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].task, Some(true));
        assert_eq!(items[1].task, Some(false));
        assert_eq!(paragraph_text(&items[0].blocks[0]), "first item");
        assert_eq!(paragraph_text(&items[0].blocks[1]), "continuation");
        assert_eq!(paragraph_text(&items[1].blocks[0]), "second item");
    }

    #[test]
    fn parses_all_five_github_alerts() {
        let src = "\
> [!NOTE]\n> Info note.\n\n\
> [!TIP]\n> Helpful tip.\n\n\
> [!IMPORTANT]\n> Key detail.\n\n\
> [!WARNING]\n> Watch out.\n\n\
> [!CAUTION]\n> Danger ahead.\n";
        let tree = parse(src);
        let kinds: Vec<_> = tree
            .blocks
            .iter()
            .map(|b| match &b.block {
                Block::Alert { kind, .. } => *kind,
                other => panic!("expected alert, got {other:?}"),
            })
            .collect();
        assert_eq!(
            kinds,
            vec![
                AlertKind::Note,
                AlertKind::Tip,
                AlertKind::Important,
                AlertKind::Warning,
                AlertKind::Caution,
            ]
        );
    }

    #[test]
    fn parses_github_footnotes_in_reference_order() {
        let src = "First[^b] then second[^a], undefined[^missing].\n\n[^a]: Alpha note.\n[^b]: Beta note.\n";
        let tree = parse(src);
        assert_eq!(tree.len(), 2, "expected paragraph + footnotes: {tree:?}");
        let Block::Paragraph { runs } = &tree.blocks[0].block else {
            panic!("expected paragraph");
        };
        let refs: Vec<_> = runs
            .iter()
            .filter_map(|r| r.style.footnote_ref.map(|n| (n, r.text.as_str())))
            .collect();
        assert_eq!(refs, vec![(1, "[1]"), (2, "[2]")]);
        assert!(paragraph_text(&tree.blocks[0].block).contains("[^missing]"));

        let Block::Footnotes { items } = &tree.blocks[1].block else {
            panic!("expected footnotes section");
        };
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].number, 1);
        assert_eq!(items[0].label, "b");
        assert_eq!(paragraph_text(&items[0].blocks[0]), "Beta note.");
        assert_eq!(items[1].number, 2);
        assert_eq!(items[1].label, "a");
        assert_eq!(paragraph_text(&items[1].blocks[0]), "Alpha note.");
    }

    #[test]
    fn parses_inline_html_formatting_and_preserves_unknown_tags() {
        let tree = parse(
            "Press <kbd>⌘K</kbd>, H<sub>2</sub>O, x<sup>2</sup>, <mark>hi</mark>, <u>under</u>, line1<br>line2, Vec<T>.",
        );
        let Block::Paragraph { runs } = &tree.blocks[0].block else {
            panic!("expected paragraph");
        };
        assert!(runs.iter().any(|r| r.style.kbd && r.text == "⌘K"));
        assert!(runs.iter().any(|r| r.style.subscript && r.text == "2"));
        assert!(runs.iter().any(|r| r.style.superscript && r.text == "2"));
        assert!(runs.iter().any(|r| r.style.mark && r.text == "hi"));
        assert!(runs.iter().any(|r| r.style.underline && r.text == "under"));
        let full = paragraph_text(&tree.blocks[0].block);
        assert!(full.contains("line1\nline2"));
        assert!(full.contains("Vec<T>"));
    }

    #[test]
    fn parses_cross_block_details_and_aligned_containers_with_markdown_inside() {
        let src = "<details open>\n<summary>Show <b>more</b></summary>\n\n- item one\n- item two\n\n</details>\n\n<div align=\"center\">\n\n# Centered Title\n\n</div>\n";
        let tree = parse(src);
        assert_eq!(tree.len(), 2, "tree: {tree:?}");
        let Block::Details {
            summary,
            open,
            children,
        } = &tree.blocks[0].block
        else {
            panic!("expected details");
        };
        assert!(*open);
        assert!(summary.iter().any(|r| r.style.bold && r.text == "more"));
        assert!(matches!(children.first(), Some(Block::List { .. })));

        let Block::Aligned { align, children } = &tree.blocks[1].block else {
            panic!("expected aligned block");
        };
        assert_eq!(*align, BlockAlign::Center);
        assert!(matches!(
            children.first(),
            Some(Block::Heading { level: 1, .. })
        ));
    }

    #[test]
    fn parses_linked_images_badge_rows_and_theme_fragments() {
        let tree = parse(
            "[![CI](https://example.com/ci.svg)](https://ci.example.com) [![Lic](https://example.com/lic.svg#gh-dark-mode-only)](https://lic.example.com)",
        );
        assert_eq!(tree.len(), 1);
        let Block::ImageRow { images } = &tree.blocks[0].block else {
            panic!("expected image row, got {:?}", tree.blocks);
        };
        assert_eq!(images.len(), 2);
        assert_eq!(images[0].link.as_deref(), Some("https://ci.example.com"));
        assert_eq!(images[1].theme_only, Some(true));
        assert_eq!(images[1].url, "https://example.com/lic.svg");
        assert_eq!(
            images[1].resolved_url(true),
            Some("https://example.com/lic.svg")
        );
        assert_eq!(images[1].resolved_url(false), None);
    }

    #[test]
    fn parses_yaml_frontmatter_and_emoji_shortcodes() {
        let src =
            "---\ntitle: Launcher\nlicense: GPL-3.0\n---\n\nShip :rocket: now `code :rocket:`";
        let tree = parse(src);
        assert_eq!(tree.len(), 2);
        let Block::Frontmatter { entries } = &tree.blocks[0].block else {
            panic!("expected frontmatter, got {:?}", tree.blocks[0].block);
        };
        assert_eq!(
            entries,
            &vec![
                ("title".into(), "Launcher".into()),
                ("license".into(), "GPL-3.0".into())
            ]
        );
        let text = paragraph_text(&tree.blocks[1].block);
        assert_eq!(text, "Ship 🚀 now code :rocket:");
    }

    #[test]
    fn tables_keep_alignment_and_cells() {
        let tree = parse("| a | b |\n|:--|--:|\n| 1<br>2 | 3 |\n");
        let Block::Table {
            header,
            rows,
            align,
        } = &tree.blocks[0].block
        else {
            panic!("expected a table");
        };

        assert_eq!(align, &[TableAlign::Left, TableAlign::Right]);
        assert_eq!(header.len(), 2);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][0][0].text, "1\n2");
        assert_eq!(rows[0][1][0].text, "3");
    }

    #[test]
    fn images_split_their_paragraph_and_keep_order() {
        let tree = parse("before ![a shot](https://example.com/x.png) after");
        assert_eq!(tree.len(), 3);
        assert_eq!(paragraph_text(&tree.blocks[0].block), "before ");
        assert_eq!(
            tree.blocks[1].block,
            Block::Image(ImageItem::simple("https://example.com/x.png", "a shot"))
        );
        assert_eq!(paragraph_text(&tree.blocks[2].block), " after");
    }

    #[test]
    fn a_standalone_image_is_one_block() {
        let tree = parse("![](data:image/png;base64,aGk=)");
        assert_eq!(tree.len(), 1);
        assert!(matches!(tree.blocks[0].block, Block::Image(_)));
    }

    #[test]
    fn images_in_table_cells_fall_back_to_alt_text() {
        let tree = parse("| a | b |\n|---|---|\n| ![alt](x.png) | plain |\n");
        let Block::Table { rows, .. } = &tree.blocks[0].block else {
            panic!("expected a table");
        };
        assert_eq!(rows[0][0][0].text, "alt");
    }

    #[test]
    fn soft_breaks_become_newlines_in_the_run() {
        let tree = parse("first\nsecond");
        assert_eq!(paragraph_text(&tree.blocks[0].block), "first\nsecond");
    }

    #[test]
    fn incremental_appends_match_full_parses() {
        let source = "# Heading\n\nA paragraph with **bold** and :rocket:.\n\n> [!TIP]\n> Pro tip.\n\n- [x] one\n- [ ] two\n\n```js\nlet x = 1;\n```\n\n<details>\n<summary>More</summary>\n\nHidden text.\n\n</details>\n\nTail[^1].\n\n[^1]: Note.\n";
        for chunk_size in [1, 3, 7, 64] {
            let mut incremental = IncrementalParser::new();
            let mut built = String::new();
            let mut chars = source.chars().peekable();
            while chars.peek().is_some() {
                let chunk = chars.by_ref().take(chunk_size).collect::<String>();
                built.push_str(&chunk);
                incremental.append(&chunk);
                assert_eq!(
                    incremental.tree(),
                    &parse(&built),
                    "divergence at {} bytes with chunk size {chunk_size}",
                    built.len()
                );
            }
        }
    }

    #[test]
    fn streamed_tables_match_full_parses() {
        let source = "**After** \u{2014} it's a proper neutral chip:\n\n\
            | State | Fill | Icon |\n\
            |---|---|---|\n\
            | Rest | white @ 0.12 | `.labelColor` (~85%) |\n\
            | Hover | white @ 0.20 | pure white |\n\
            | Pressed | white @ 0.26 | pure white |\n\
            | Copied | green @ 0.12 | `.systemGreen` |\n\n\
            It now reads as a real button sitting beside Export.";
        for chunk_size in [1, 2, 3, 5, 7, 11, 17, 64] {
            let mut incremental = IncrementalParser::new();
            let mut built = String::new();
            let mut chars = source.chars().peekable();
            while chars.peek().is_some() {
                let chunk = chars.by_ref().take(chunk_size).collect::<String>();
                built.push_str(&chunk);
                incremental.append(&chunk);
                assert_eq!(
                    incremental.tree(),
                    &parse(&built),
                    "divergence at {} bytes with chunk size {chunk_size}",
                    built.len()
                );
            }
        }
    }

    #[test]
    fn streamed_inline_images_do_not_duplicate_blocks() {
        let source = "before ![a shot](https://example.com/x.png) after, and more prose.";
        for chunk_size in [1, 3, 7] {
            let mut incremental = IncrementalParser::new();
            let mut built = String::new();
            let mut chars = source.chars().peekable();
            while chars.peek().is_some() {
                let chunk = chars.by_ref().take(chunk_size).collect::<String>();
                built.push_str(&chunk);
                incremental.append(&chunk);
                assert_eq!(
                    incremental.tree(),
                    &parse(&built),
                    "divergence at {} bytes with chunk size {chunk_size}",
                    built.len()
                );
            }
        }
    }

    #[test]
    fn set_text_appends_incrementally_and_resets_on_rewrite() {
        let mut parser = IncrementalParser::new();
        parser.set_text("hello");
        parser.set_text("hello world");
        assert_eq!(parser.text(), "hello world");
        assert_eq!(parser.tree(), &parse("hello world"));

        // A non-append edit still lands on the right tree.
        parser.set_text("different");
        assert_eq!(parser.tree(), &parse("different"));
    }

    #[test]
    fn link_definitions_force_full_reparses() {
        let mut parser = IncrementalParser::new();
        parser.set_text("See [docs].\n\n[docs]: https://example.com\n");
        assert!(parser.full_reparse_only);

        parser.set_text("See [docs].\n\n[docs]: https://example.com\n\nMore.");
        assert_eq!(
            parser.tree(),
            &parse("See [docs].\n\n[docs]: https://example.com\n\nMore.")
        );
        let Block::Paragraph { runs } = &parser.tree().blocks[0].block else {
            panic!("expected a paragraph");
        };
        assert!(
            runs.iter().any(|run| run.style.link.is_some()),
            "the definition should resolve the earlier reference"
        );
    }

    #[test]
    fn display_tree_closes_hanging_emphasis_while_streaming() {
        let mut parser = IncrementalParser::new();
        parser.set_text("Settled.\n\nNow **bold");

        // The canonical tree keeps the markers literal.
        let Block::Paragraph { runs } = &parser.tree().blocks[1].block else {
            panic!("expected a paragraph");
        };
        assert!(runs.iter().all(|run| !run.style.bold));

        // The display tree styles it immediately.
        let display = parser.display_tree();
        assert_eq!(display.len(), 2);
        let Block::Paragraph { runs } = &display.blocks[1].block else {
            panic!("expected a paragraph");
        };
        assert!(
            runs.iter().any(|run| run.style.bold && run.text == "bold"),
            "streaming bold should be styled before its closer arrives: {runs:?}"
        );
        // Settled blocks are untouched.
        assert_eq!(display.blocks[0], parser.tree().blocks[0]);
    }

    #[test]
    fn display_tree_leaves_code_blocks_literal() {
        let mut parser = IncrementalParser::new();
        parser.set_text("```rust\nlet a = **b;\n");
        assert_eq!(parser.display_tree(), *parser.tree());
    }

    #[test]
    fn document_mode_folds_soft_breaks_cleanly() {
        let latin = parse_with_soft_break_folding("hello\nworld", true);
        let Block::Paragraph { runs } = &latin.blocks[0].block else {
            panic!("expected paragraph");
        };
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].text, "hello world");

        let cjk = parse_with_soft_break_folding("中文第一行\n中文第二行", true);
        let Block::Paragraph { runs } = &cjk.blocks[0].block else {
            panic!("expected paragraph");
        };
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].text, "中文第一行中文第二行");
    }

    #[test]
    fn deduplicates_github_heading_slugs() {
        let tree = parse("# Intro\n\n## Intro\n\n### Intro\n");
        let ids: Vec<_> = tree
            .blocks
            .iter()
            .map(|b| match &b.block {
                Block::Heading { id, .. } => id.clone(),
                _ => None,
            })
            .collect();
        assert_eq!(
            ids,
            vec![
                Some("intro".into()),
                Some("intro-1".into()),
                Some("intro-2".into()),
            ]
        );
    }
}
