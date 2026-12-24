//! Safe GitHub Flavored Markdown HTML parser.
//!
//! Handles GitHub's supported inline and block HTML subset (`<br>`, `<kbd>`,
//! `<sup>`, `<sub>`, `<mark>`, `<u>`, `<ins>`, `<b>`, `<strong>`, `<i>`,
//! `<em>`, `<s>`, `<del>`, `<code>`, `<a>`, `<img>`, `<picture>`, `<details>`,
//! `<summary>`, `<div align=...>`, `<p align=...>`, `<center>`, `<h1..h6>`,
//! `<hr>`, `<blockquote>`, `<pre>`, `<ul>`, `<ol>`, `<table>`, `<dl>`, and
//! HTML comments `<!-- ... -->`).
//!
//! Safety and fidelity rules:
//! - GFM §6.11 disallowed raw HTML tags (`<title>`, `<textarea>`, `<style>`,
//!   `<xmp>`, `<iframe>`, `<noembed>`, `<noframes>`, `<script>`, `<plaintext>`)
//!   are ALWAYS preserved as literal text.
//! - Unknown or placeholder tags (such as `<T>`, `<user-id>`, `<Component />`)
//!   are ALWAYS preserved as literal text so technical/agent prose discussing
//!   generics or XML never loses angle-bracket tokens.

use std::borrow::Cow;

use super::parser::{
    Block, BlockAlign, DefinitionItem, ImageItem, InlinePiece, InlineRun, InlineStyle, ListItem,
    TableAlign, normalize_link_url, split_theme_image_url,
};

/// GFM §6.11 disallowed raw HTML tag names — must always render literally.
pub fn is_disallowed_tag(name: &str) -> bool {
    matches!(
        name,
        "title"
            | "textarea"
            | "style"
            | "xmp"
            | "iframe"
            | "noembed"
            | "noframes"
            | "script"
            | "plaintext"
    )
}

/// Parsed HTML tag `<name attr="value" ... />` or `</name>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HtmlTag {
    pub name: String,
    pub is_closing: bool,
    pub self_closing: bool,
    pub attrs: Vec<(String, String)>,
}

impl HtmlTag {
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn has_attr(&self, name: &str) -> bool {
        self.attrs.iter().any(|(k, _)| k == name)
    }

    pub fn align(&self) -> Option<BlockAlign> {
        match self.attr("align")?.trim().to_ascii_lowercase().as_str() {
            "center" => Some(BlockAlign::Center),
            "right" => Some(BlockAlign::Right),
            "left" => Some(BlockAlign::Left),
            _ => None,
        }
    }

    pub fn table_align(&self) -> Option<TableAlign> {
        match self.attr("align")?.trim().to_ascii_lowercase().as_str() {
            "center" => Some(TableAlign::Center),
            "right" => Some(TableAlign::Right),
            "left" => Some(TableAlign::Left),
            _ => None,
        }
    }

    pub fn dimension_attr(&self, name: &str) -> Option<f32> {
        let raw = self.attr(name)?.trim();
        let numeric = raw.strip_suffix("px").unwrap_or(raw).trim();
        if numeric.ends_with('%') {
            return None;
        }
        numeric
            .parse::<f32>()
            .ok()
            .filter(|&v| v > 0.0 && v.is_finite())
    }
}

/// Decode common named and numeric HTML character references.
pub fn decode_entities(text: &str) -> Cow<'_, str> {
    if !text.as_bytes().contains(&b'&') {
        return Cow::Borrowed(text);
    }
    let bytes = text.as_bytes();
    let mut out: Option<String> = None;
    let mut copied = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] != b'&' {
            i += 1;
            continue;
        }
        let Some(semi_rel) = bytes[i + 1..bytes.len().min(i + 16)]
            .iter()
            .position(|&b| b == b';')
        else {
            i += 1;
            continue;
        };
        let end = i + 1 + semi_rel;
        let entity = &text[i + 1..end];
        if let Some(decoded) = decode_single_entity(entity) {
            let buf = out.get_or_insert_with(|| String::with_capacity(text.len()));
            buf.push_str(&text[copied..i]);
            buf.push_str(&decoded);
            copied = end + 1;
            i = end + 1;
        } else {
            i += 1;
        }
    }

    match out {
        Some(mut buf) => {
            buf.push_str(&text[copied..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(text),
    }
}

fn decode_single_entity(entity: &str) -> Option<Cow<'static, str>> {
    if let Some(num) = entity.strip_prefix('#') {
        let code = if let Some(hex) = num.strip_prefix('x').or_else(|| num.strip_prefix('X')) {
            u32::from_str_radix(hex, 16).ok()?
        } else {
            num.parse::<u32>().ok()?
        };
        if code == 0 {
            return Some(Cow::Borrowed("\u{FFFD}"));
        }
        return char::from_u32(code).map(|ch| Cow::Owned(ch.to_string()));
    }
    Some(Cow::Borrowed(match entity {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        "nbsp" => "\u{00A0}",
        "mdash" => "—",
        "ndash" => "–",
        "hellip" => "…",
        "copy" => "©",
        "reg" => "®",
        "trade" => "™",
        "times" => "×",
        "divide" => "÷",
        "plusmn" => "±",
        "larr" => "←",
        "rarr" => "→",
        "uarr" => "↑",
        "darr" => "↓",
        "harr" => "↔",
        "laquo" => "«",
        "raquo" => "»",
        "bull" => "•",
        "middot" => "·",
        "deg" => "°",
        "sect" => "§",
        "para" => "¶",
        "euro" => "€",
        "pound" => "£",
        "yen" => "¥",
        "cent" => "¢",
        "lsquo" => "‘",
        "rsquo" => "’",
        "ldquo" => "“",
        "rdquo" => "”",
        "zwj" => "\u{200D}",
        "zwnj" => "\u{200C}",
        _ => return None,
    }))
}

/// Parse an HTML comment starting at index 0 (`<!-- ... -->`), returning total
/// bytes consumed.
pub fn parse_comment(input: &str) -> Option<usize> {
    let rest = input.strip_prefix("<!--")?;
    let end = rest.find("-->")?;
    Some(4 + end + 3)
}

/// Parse one HTML tag starting at byte 0 of `input`, returning `(tag, bytes_consumed)`.
pub fn parse_tag(input: &str) -> Option<(HtmlTag, usize)> {
    let bytes = input.as_bytes();
    if bytes.first() != Some(&b'<') || bytes.len() < 3 {
        return None;
    }
    if input.starts_with("<!--") || input.starts_with("<!") || input.starts_with("<?") {
        return None;
    }

    let mut i = 1usize;
    let is_closing = if bytes.get(i) == Some(&b'/') {
        i += 1;
        true
    } else {
        false
    };

    let name_start = i;
    if !bytes.get(i).is_some_and(u8::is_ascii_alphabetic) {
        return None;
    }
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
        i += 1;
    }
    let name = input[name_start..i].to_ascii_lowercase();

    // Closing tag: `</name>` with optional trailing whitespace.
    if is_closing {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i) == Some(&b'>') {
            return Some((
                HtmlTag {
                    name,
                    is_closing: true,
                    self_closing: false,
                    attrs: Vec::new(),
                },
                i + 1,
            ));
        }
        return None;
    }

    let mut attrs = Vec::new();
    let mut self_closing = false;
    loop {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        if bytes[i] == b'>' {
            return Some((
                HtmlTag {
                    name,
                    is_closing: false,
                    self_closing,
                    attrs,
                },
                i + 1,
            ));
        }
        if bytes[i] == b'/' {
            if bytes.get(i + 1) == Some(&b'>') {
                self_closing = true;
                return Some((
                    HtmlTag {
                        name,
                        is_closing: false,
                        self_closing,
                        attrs,
                    },
                    i + 2,
                ));
            }
            return None;
        }

        // Attribute name.
        let attr_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && !matches!(bytes[i], b'=' | b'>' | b'/' | b'<' | b'"' | b'\'')
        {
            i += 1;
        }
        if i == attr_start {
            return None;
        }
        let attr_name = input[attr_start..i].to_ascii_lowercase();

        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let attr_value = if bytes.get(i) == Some(&b'=') {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() {
                return None;
            }
            match bytes[i] {
                b'"' | b'\'' => {
                    let quote = bytes[i];
                    i += 1;
                    let val_start = i;
                    while i < bytes.len() && bytes[i] != quote {
                        i += 1;
                    }
                    if i >= bytes.len() {
                        return None;
                    }
                    let val = decode_entities(&input[val_start..i]).into_owned();
                    i += 1;
                    val
                }
                _ => {
                    let val_start = i;
                    while i < bytes.len()
                        && !bytes[i].is_ascii_whitespace()
                        && !matches!(bytes[i], b'>' | b'<' | b'"' | b'\'' | b'=')
                    {
                        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'>') {
                            break;
                        }
                        i += 1;
                    }
                    decode_entities(&input[val_start..i]).into_owned()
                }
            }
        } else {
            String::new()
        };
        attrs.push((attr_name, attr_value));
    }
}

/// Action for a single inline HTML event emitted by `pulldown-cmark`.
#[derive(Clone, Debug)]
pub enum InlineHtmlAction {
    /// Ignored (HTML comment, `<wbr>`, transparent tags).
    Ignore,
    /// `<br>` hard line break.
    Break,
    /// Opening inline style tag.
    StyleOpen {
        tag: String,
        style: InlineHtmlStyle,
    },
    /// Closing inline style tag.
    StyleClose(String),
    /// Standalone `<img>` element.
    Image(ImageItem),
    /// `<picture>` start/source/end for theme-aware images.
    PictureOpen,
    PictureSource {
        prefers_dark: Option<bool>,
        srcset: String,
    },
    PictureClose,
    /// Unknown or disallowed tag — keep raw literal text.
    Literal,
}

#[derive(Clone, Debug)]
pub enum InlineHtmlStyle {
    Bold,
    Italic,
    Strikethrough,
    Underline,
    Code,
    Kbd,
    Mark,
    Superscript,
    Subscript,
    Link {
        href: Option<String>,
        title: Option<String>,
    },
    Transparent,
}

impl InlineHtmlStyle {
    pub fn apply(&self, style: &mut InlineStyle) {
        match self {
            Self::Bold => style.bold = true,
            Self::Italic => style.italic = true,
            Self::Strikethrough => style.strikethrough = true,
            Self::Underline => style.underline = true,
            Self::Code => style.code = true,
            Self::Kbd => style.kbd = true,
            Self::Mark => style.mark = true,
            Self::Superscript => style.superscript = true,
            Self::Subscript => style.subscript = true,
            Self::Link { href, title } => {
                if let Some(href) = href {
                    style.link = Some(href.clone());
                }
                if let Some(title) = title {
                    style.link_title = Some(title.clone());
                }
            }
            Self::Transparent => {}
        }
    }
}

fn image_from_tag(tag: &HtmlTag, link: Option<String>) -> Option<ImageItem> {
    let raw_src = tag.attr("src")?.trim();
    if raw_src.is_empty() {
        return None;
    }
    let alt = tag.attr("alt").unwrap_or_default().to_owned();
    let title = tag
        .attr("title")
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned);
    let width = tag.dimension_attr("width");
    let height = tag.dimension_attr("height");
    let (url, theme_only) = split_theme_image_url(raw_src);
    Some(ImageItem {
        url,
        alt,
        title,
        link,
        width,
        height,
        dark_url: None,
        light_url: None,
        theme_only,
    })
}

fn parse_picture_source(tag: &HtmlTag) -> Option<(Option<bool>, String)> {
    let srcset = tag.attr("srcset")?.trim();
    let first_url = srcset.split(',').next()?.split_whitespace().next()?;
    if first_url.is_empty() {
        return None;
    }
    let media = tag.attr("media").unwrap_or_default().to_ascii_lowercase();
    let prefers_dark = if media.contains("prefers-color-scheme") {
        if media.contains("dark") {
            Some(true)
        } else if media.contains("light") {
            Some(false)
        } else {
            None
        }
    } else {
        None
    };
    Some((prefers_dark, first_url.to_owned()))
}

/// Classify a single `Event::InlineHtml` chunk from `pulldown-cmark`.
pub fn classify_inline_html(raw: &str, current_link: Option<&str>) -> InlineHtmlAction {
    let trimmed = raw.trim();
    if parse_comment(trimmed).is_some_and(|len| len == trimmed.len()) {
        return InlineHtmlAction::Ignore;
    }
    let Some((tag, consumed)) = parse_tag(trimmed) else {
        return InlineHtmlAction::Literal;
    };
    if consumed != trimmed.len() || is_disallowed_tag(&tag.name) {
        return InlineHtmlAction::Literal;
    }

    if tag.is_closing {
        return match tag.name.as_str() {
            "picture" => InlineHtmlAction::PictureClose,
            "b" | "strong" | "i" | "em" | "cite" | "var" | "dfn" | "s" | "del" | "strike" | "u"
            | "ins" | "code" | "tt" | "samp" | "kbd" | "mark" | "sup" | "sub" | "a" | "span"
            | "small" | "abbr" | "q" | "bdi" | "bdo" | "ruby" | "rt" | "rp" => {
                InlineHtmlAction::StyleClose(tag.name)
            }
            "br" | "wbr" | "img" | "source" => InlineHtmlAction::Ignore,
            _ => InlineHtmlAction::Literal,
        };
    }

    match tag.name.as_str() {
        "br" => InlineHtmlAction::Break,
        "wbr" => InlineHtmlAction::Ignore,
        "img" => match image_from_tag(&tag, current_link.map(str::to_owned)) {
            Some(item) => InlineHtmlAction::Image(item),
            None => InlineHtmlAction::Ignore,
        },
        "picture" => InlineHtmlAction::PictureOpen,
        "source" => match parse_picture_source(&tag) {
            Some((prefers_dark, srcset)) => InlineHtmlAction::PictureSource {
                prefers_dark,
                srcset,
            },
            None => InlineHtmlAction::Ignore,
        },
        "b" | "strong" => InlineHtmlAction::StyleOpen {
            tag: tag.name,
            style: InlineHtmlStyle::Bold,
        },
        "i" | "em" | "cite" | "var" | "dfn" => InlineHtmlAction::StyleOpen {
            tag: tag.name,
            style: InlineHtmlStyle::Italic,
        },
        "s" | "del" | "strike" => InlineHtmlAction::StyleOpen {
            tag: tag.name,
            style: InlineHtmlStyle::Strikethrough,
        },
        "u" | "ins" => InlineHtmlAction::StyleOpen {
            tag: tag.name,
            style: InlineHtmlStyle::Underline,
        },
        "code" | "tt" | "samp" => InlineHtmlAction::StyleOpen {
            tag: tag.name,
            style: InlineHtmlStyle::Code,
        },
        "kbd" => InlineHtmlAction::StyleOpen {
            tag: tag.name,
            style: InlineHtmlStyle::Kbd,
        },
        "mark" => InlineHtmlAction::StyleOpen {
            tag: tag.name,
            style: InlineHtmlStyle::Mark,
        },
        "sup" => InlineHtmlAction::StyleOpen {
            tag: tag.name,
            style: InlineHtmlStyle::Superscript,
        },
        "sub" => InlineHtmlAction::StyleOpen {
            tag: tag.name,
            style: InlineHtmlStyle::Subscript,
        },
        "a" => {
            let href = tag
                .attr("href")
                .map(str::trim)
                .filter(|h| !h.is_empty())
                .map(normalize_link_url);
            let title = tag
                .attr("title")
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_owned);
            InlineHtmlAction::StyleOpen {
                tag: tag.name,
                style: InlineHtmlStyle::Link { href, title },
            }
        }
        "span" | "small" | "abbr" | "q" | "bdi" | "bdo" | "ruby" | "rt" | "rp" => {
            InlineHtmlAction::StyleOpen {
                tag: tag.name,
                style: InlineHtmlStyle::Transparent,
            }
        }
        _ => InlineHtmlAction::Literal,
    }
}

// ── Block-level HTML parsing ───────────────────────────────────────────────

/// Tokens emitted from an `HtmlBlock` so cross-block Markdown containers
/// (`<details>`, `<div align="center">`, `<center>`) can wrap subsequent
/// CommonMark/GFM blocks parsed by `pulldown-cmark`.
#[derive(Clone, Debug)]
pub enum HtmlBlockToken {
    Block(Block),
    DetailsOpen {
        open: bool,
        summary: Option<Vec<InlineRun>>,
    },
    Summary(Vec<InlineRun>),
    DetailsClose,
    AlignOpen(BlockAlign),
    AlignClose,
}

/// True when `tag_name` is a recognized safe GitHub block-level HTML tag.
fn is_known_block_tag(name: &str) -> bool {
    matches!(
        name,
        "details"
            | "summary"
            | "div"
            | "p"
            | "center"
            | "section"
            | "article"
            | "header"
            | "footer"
            | "main"
            | "aside"
            | "figure"
            | "figcaption"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "hr"
            | "blockquote"
            | "pre"
            | "ul"
            | "ol"
            | "li"
            | "table"
            | "thead"
            | "tbody"
            | "tfoot"
            | "tr"
            | "th"
            | "td"
            | "dl"
            | "dt"
            | "dd"
            | "picture"
            | "img"
            | "br"
            | "a"
            | "b"
            | "strong"
            | "i"
            | "em"
            | "s"
            | "del"
            | "strike"
            | "u"
            | "ins"
            | "code"
            | "kbd"
            | "mark"
            | "sup"
            | "sub"
            | "span"
            | "small"
            | "abbr"
            | "q"
    )
}

/// Parse a `Tag::HtmlBlock` payload into structured [`HtmlBlockToken`]s.
///
/// Returns `None` when the HTML block contains GFM-disallowed raw HTML or
/// unrecognized markup, signaling the caller to preserve it as literal text.
pub fn parse_html_block(raw: &str) -> Option<Vec<HtmlBlockToken>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some(Vec::new());
    }

    // Check first meaningful tag or comment to quickly reject disallowed / unknown HTML.
    let mut probe = trimmed;
    let mut saw_comment = false;
    while probe.starts_with("<!--") {
        let len = parse_comment(probe)?;
        saw_comment = true;
        probe = probe[len..].trim_start();
    }
    if probe.is_empty() {
        return saw_comment.then(Vec::new);
    }
    if let Some((first_tag, _)) = parse_tag(probe) {
        if is_disallowed_tag(&first_tag.name) || !is_known_block_tag(&first_tag.name) {
            return None;
        }
    } else {
        return None;
    }

    let mut parser = HtmlBlockParser {
        input: trimmed,
        pos: 0,
    };
    let tokens = parser.parse_tokens();
    Some(tokens)
}

/// Quick check used by `IncrementalParser` to detect cross-block HTML containers
/// (`<details>`, `<div align=...>`, `<center>`) that span across blank lines.
pub fn has_cross_block_html_container(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<'
            && let Some((tag, _)) = parse_tag(&text[i..])
        {
            if matches!(tag.name.as_str(), "details" | "center")
                || (matches!(tag.name.as_str(), "div" | "p" | "section" | "header")
                    && (tag.is_closing || tag.align().is_some()))
            {
                return true;
            }
        }
        i += 1;
    }
    false
}

struct HtmlBlockParser<'a> {
    input: &'a str,
    pos: usize,
}

impl<'a> HtmlBlockParser<'a> {
    fn rest(&self) -> &'a str {
        &self.input[self.pos..]
    }

    fn skip_ws(&mut self) {
        while let Some(ch) = self.rest().chars().next() {
            if ch.is_whitespace() {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
    }

    fn parse_tokens(&mut self) -> Vec<HtmlBlockToken> {
        let mut out = Vec::new();
        while self.pos < self.input.len() {
            self.skip_ws();
            if self.pos >= self.input.len() {
                break;
            }
            if let Some(comment_len) = parse_comment(self.rest()) {
                self.pos += comment_len;
                continue;
            }
            if let Some((tag, len)) = parse_tag(self.rest()) {
                if is_disallowed_tag(&tag.name) {
                    let end = self.find_matching_close(&tag.name, self.pos + len);
                    let literal = self.input[self.pos..end].trim();
                    if !literal.is_empty() {
                        out.push(HtmlBlockToken::Block(Block::Paragraph {
                            runs: vec![InlineRun {
                                text: literal.to_owned(),
                                style: InlineStyle::default(),
                            }],
                        }));
                    }
                    self.pos = end;
                    continue;
                }

                if tag.is_closing {
                    self.pos += len;
                    match tag.name.as_str() {
                        "details" => out.push(HtmlBlockToken::DetailsClose),
                        "div" | "p" | "center" | "section" | "article" | "header" | "footer"
                        | "main" | "aside" | "figure" => out.push(HtmlBlockToken::AlignClose),
                        _ => {}
                    }
                    continue;
                }

                match tag.name.as_str() {
                    "hr" => {
                        self.pos += len;
                        out.push(HtmlBlockToken::Block(Block::Rule));
                    }
                    "br" => {
                        self.pos += len;
                    }
                    "details" => {
                        let open = tag.has_attr("open");
                        let inner_start = self.pos + len;
                        if let Some((inner_end, after_close)) =
                            self.find_balanced_close("details", inner_start)
                        {
                            let inner = &self.input[inner_start..inner_end];
                            let block = parse_details_inner(inner, open);
                            out.push(HtmlBlockToken::Block(block));
                            self.pos = after_close;
                        } else {
                            // Unclosed in this HtmlBlock — opens a cross-block container.
                            self.pos = inner_start;
                            self.skip_ws();
                            let summary = self.try_consume_summary();
                            out.push(HtmlBlockToken::DetailsOpen { open, summary });
                        }
                    }
                    "summary" => {
                        let inner_start = self.pos + len;
                        if let Some((inner_end, after_close)) =
                            self.find_balanced_close("summary", inner_start)
                        {
                            let summary =
                                parse_inline_html_runs(&self.input[inner_start..inner_end]);
                            out.push(HtmlBlockToken::Summary(summary));
                            self.pos = after_close;
                        } else {
                            let summary = parse_inline_html_runs(&self.input[inner_start..]);
                            out.push(HtmlBlockToken::Summary(summary));
                            self.pos = self.input.len();
                        }
                    }
                    "center" => {
                        let inner_start = self.pos + len;
                        if let Some((inner_end, after_close)) =
                            self.find_balanced_close("center", inner_start)
                        {
                            let children =
                                parse_html_fragment_blocks(&self.input[inner_start..inner_end]);
                            if !children.is_empty() {
                                out.push(HtmlBlockToken::Block(Block::Aligned {
                                    align: BlockAlign::Center,
                                    children,
                                }));
                            }
                            self.pos = after_close;
                        } else {
                            self.pos = inner_start;
                            out.push(HtmlBlockToken::AlignOpen(BlockAlign::Center));
                        }
                    }
                    "div" | "p" | "section" | "article" | "header" | "footer" | "main"
                    | "aside" | "figure" | "figcaption" => {
                        let align = tag.align();
                        let inner_start = self.pos + len;
                        if let Some((inner_end, after_close)) =
                            self.find_balanced_close(&tag.name, inner_start)
                        {
                            let children =
                                parse_html_fragment_blocks(&self.input[inner_start..inner_end]);
                            if !children.is_empty() {
                                if let Some(align) = align.filter(|&a| a != BlockAlign::Left) {
                                    out.push(HtmlBlockToken::Block(Block::Aligned {
                                        align,
                                        children,
                                    }));
                                } else {
                                    for block in children {
                                        out.push(HtmlBlockToken::Block(block));
                                    }
                                }
                            }
                            self.pos = after_close;
                        } else {
                            self.pos = inner_start;
                            if let Some(align) = align {
                                out.push(HtmlBlockToken::AlignOpen(align));
                            }
                        }
                    }
                    "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                        let level = tag.name.as_bytes()[1] - b'0';
                        let align = tag.align().unwrap_or(BlockAlign::Left);
                        let explicit_id = tag
                            .attr("id")
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        let inner_start = self.pos + len;
                        let (inner_end, after_close) = self
                            .find_balanced_close(&tag.name, inner_start)
                            .unwrap_or((self.input.len(), self.input.len()));
                        let runs = parse_inline_html_runs(&self.input[inner_start..inner_end]);
                        if !runs.is_empty() {
                            out.push(HtmlBlockToken::Block(Block::Heading {
                                level,
                                runs,
                                id: explicit_id,
                                align,
                            }));
                        }
                        self.pos = after_close;
                    }
                    "blockquote" => {
                        let inner_start = self.pos + len;
                        let (inner_end, after_close) = self
                            .find_balanced_close("blockquote", inner_start)
                            .unwrap_or((self.input.len(), self.input.len()));
                        let children =
                            parse_html_fragment_blocks(&self.input[inner_start..inner_end]);
                        if !children.is_empty() {
                            out.push(HtmlBlockToken::Block(Block::BlockQuote { children }));
                        }
                        self.pos = after_close;
                    }
                    "pre" => {
                        let inner_start = self.pos + len;
                        let (inner_end, after_close) = self
                            .find_balanced_close("pre", inner_start)
                            .unwrap_or((self.input.len(), self.input.len()));
                        let (language, code) = parse_pre_inner(&self.input[inner_start..inner_end]);
                        out.push(HtmlBlockToken::Block(Block::CodeBlock { language, code }));
                        self.pos = after_close;
                    }
                    "ul" | "ol" => {
                        let ordered_start = if tag.name == "ol" {
                            Some(
                                tag.attr("start")
                                    .and_then(|s| s.trim().parse::<u64>().ok())
                                    .unwrap_or(1),
                            )
                        } else {
                            None
                        };
                        let inner_start = self.pos + len;
                        let (inner_end, after_close) = self
                            .find_balanced_close(&tag.name, inner_start)
                            .unwrap_or((self.input.len(), self.input.len()));
                        let items = parse_html_list_items(&self.input[inner_start..inner_end]);
                        if !items.is_empty() {
                            out.push(HtmlBlockToken::Block(Block::List {
                                ordered_start,
                                items,
                            }));
                        }
                        self.pos = after_close;
                    }
                    "table" => {
                        let inner_start = self.pos + len;
                        let (inner_end, after_close) = self
                            .find_balanced_close("table", inner_start)
                            .unwrap_or((self.input.len(), self.input.len()));
                        if let Some(table) = parse_html_table(&self.input[inner_start..inner_end]) {
                            out.push(HtmlBlockToken::Block(table));
                        }
                        self.pos = after_close;
                    }
                    "dl" => {
                        let inner_start = self.pos + len;
                        let (inner_end, after_close) = self
                            .find_balanced_close("dl", inner_start)
                            .unwrap_or((self.input.len(), self.input.len()));
                        let items = parse_html_dl(&self.input[inner_start..inner_end]);
                        if !items.is_empty() {
                            out.push(HtmlBlockToken::Block(Block::DefinitionList { items }));
                        }
                        self.pos = after_close;
                    }
                    "picture" => {
                        let inner_start = self.pos + len;
                        let (inner_end, after_close) = self
                            .find_balanced_close("picture", inner_start)
                            .unwrap_or((self.input.len(), self.input.len()));
                        if let Some(image) =
                            parse_picture_inner(&self.input[inner_start..inner_end], None)
                        {
                            out.push(HtmlBlockToken::Block(Block::Image(image)));
                        }
                        self.pos = after_close;
                    }
                    "img" => {
                        self.pos += len;
                        if let Some(image) = image_from_tag(&tag, None) {
                            out.push(HtmlBlockToken::Block(Block::Image(image)));
                        }
                    }
                    _ => {
                        // Inline HTML fragment at block level (e.g. `<a href="..."><img .../></a>`
                        // or `<kbd>Cmd</kbd> + <kbd>K</kbd>`).
                        let end = self.consume_inline_span_until_block_tag();
                        let blocks = parse_inline_html_blocks(&self.input[self.pos..end]);
                        for block in blocks {
                            out.push(HtmlBlockToken::Block(block));
                        }
                        self.pos = end;
                    }
                }
            } else {
                // Plain text up to the next block-level HTML tag.
                let end = self.consume_inline_span_until_block_tag();
                let blocks = parse_inline_html_blocks(&self.input[self.pos..end]);
                for block in blocks {
                    out.push(HtmlBlockToken::Block(block));
                }
                self.pos = end;
            }
        }
        out
    }

    fn try_consume_summary(&mut self) -> Option<Vec<InlineRun>> {
        let (tag, len) = parse_tag(self.rest())?;
        if tag.is_closing || tag.name != "summary" {
            return None;
        }
        let inner_start = self.pos + len;
        let (inner_end, after_close) = self
            .find_balanced_close("summary", inner_start)
            .unwrap_or((self.input.len(), self.input.len()));
        let runs = parse_inline_html_runs(&self.input[inner_start..inner_end]);
        self.pos = after_close;
        Some(runs)
    }

    fn find_balanced_close(&self, tag_name: &str, start: usize) -> Option<(usize, usize)> {
        let mut depth = 1usize;
        let mut i = start;
        let bytes = self.input.as_bytes();
        while i < bytes.len() {
            if bytes[i] == b'<' {
                if let Some(comment_len) = parse_comment(&self.input[i..]) {
                    i += comment_len;
                    continue;
                }
                if let Some((tag, len)) = parse_tag(&self.input[i..])
                    && tag.name == tag_name
                {
                    if tag.is_closing {
                        depth -= 1;
                        if depth == 0 {
                            return Some((i, i + len));
                        }
                    } else if !tag.self_closing {
                        depth += 1;
                    }
                    i += len;
                    continue;
                }
            }
            i += 1;
        }
        None
    }

    fn find_matching_close(&self, tag_name: &str, start: usize) -> usize {
        self.find_balanced_close(tag_name, start)
            .map_or(self.input.len(), |(_, after)| after)
    }

    fn consume_inline_span_until_block_tag(&self) -> usize {
        let mut i = self.pos;
        let bytes = self.input.as_bytes();
        while i < bytes.len() {
            if bytes[i] == b'<' {
                if let Some(comment_len) = parse_comment(&self.input[i..]) {
                    i += comment_len;
                    continue;
                }
                if let Some((tag, len)) = parse_tag(&self.input[i..]) {
                    let is_structural = matches!(
                        tag.name.as_str(),
                        "details"
                            | "summary"
                            | "div"
                            | "p"
                            | "center"
                            | "section"
                            | "article"
                            | "header"
                            | "footer"
                            | "main"
                            | "aside"
                            | "figure"
                            | "figcaption"
                            | "h1"
                            | "h2"
                            | "h3"
                            | "h4"
                            | "h5"
                            | "h6"
                            | "hr"
                            | "blockquote"
                            | "pre"
                            | "ul"
                            | "ol"
                            | "table"
                            | "dl"
                    );
                    if is_structural && i > self.pos {
                        return i;
                    }
                    i += len;
                    continue;
                }
            }
            i += 1;
        }
        self.input.len()
    }
}

fn parse_html_fragment_blocks(fragment: &str) -> Vec<Block> {
    let trimmed = fragment.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut parser = HtmlBlockParser {
        input: trimmed,
        pos: 0,
    };
    let tokens = parser.parse_tokens();
    let mut blocks = Vec::new();
    for token in tokens {
        if let HtmlBlockToken::Block(block) = token {
            blocks.push(block);
        }
    }
    blocks
}

fn parse_details_inner(inner: &str, open: bool) -> Block {
    let mut parser = HtmlBlockParser {
        input: inner.trim(),
        pos: 0,
    };
    parser.skip_ws();
    let summary = parser.try_consume_summary().unwrap_or_else(|| {
        vec![InlineRun {
            text: "Details".to_owned(),
            style: InlineStyle::default(),
        }]
    });
    let body = parser.rest().trim();
    let children = if body.is_empty() {
        Vec::new()
    } else if body.starts_with('<') && parse_tag(body).is_some() {
        parse_html_fragment_blocks(body)
    } else {
        super::parser::parse(body)
            .blocks
            .into_iter()
            .map(|top| top.block)
            .collect()
    };
    Block::Details {
        summary,
        open,
        children,
    }
}

fn parse_pre_inner(inner: &str) -> (Option<String>, String) {
    let trimmed = inner.trim_matches(|c| c == '\r' || c == '\n');
    if let Some((tag, len)) = parse_tag(trimmed)
        && !tag.is_closing
        && tag.name == "code"
    {
        let language = tag.attr("class").and_then(|classes| {
            classes.split_whitespace().find_map(|cls| {
                cls.strip_prefix("language-")
                    .or_else(|| cls.strip_prefix("lang-"))
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
        });
        let rest = &trimmed[len..];
        let body = rest
            .rfind("</code>")
            .or_else(|| rest.rfind("</CODE>"))
            .map_or(rest, |idx| &rest[..idx]);
        let code = decode_entities(body)
            .trim_start_matches('\n')
            .trim_end_matches('\n')
            .to_owned();
        return (language, code);
    }
    (None, decode_entities(trimmed).into_owned())
}

fn parse_html_list_items(inner: &str) -> Vec<ListItem> {
    let mut items = Vec::new();
    let mut pos = 0usize;
    let bytes = inner.as_bytes();
    while pos < bytes.len() {
        if bytes[pos] == b'<'
            && let Some((tag, len)) = parse_tag(&inner[pos..])
            && !tag.is_closing
            && tag.name == "li"
        {
            let content_start = pos + len;
            let helper = HtmlBlockParser {
                input: inner,
                pos: content_start,
            };
            let (content_end, after_close) = helper
                .find_balanced_close("li", content_start)
                .unwrap_or_else(|| {
                    // HTML `<li>` may omit `</li>` before the next `<li>`.
                    let mut scan = content_start;
                    while scan < bytes.len() {
                        if bytes[scan] == b'<'
                            && let Some((next_tag, _)) = parse_tag(&inner[scan..])
                            && !next_tag.is_closing
                            && next_tag.name == "li"
                        {
                            return (scan, scan);
                        }
                        scan += 1;
                    }
                    (inner.len(), inner.len())
                });
            let body = inner[content_start..content_end].trim();
            let blocks = parse_html_fragment_blocks(body);
            items.push(ListItem { task: None, blocks });
            pos = after_close;
            continue;
        }
        pos += 1;
    }
    items
}

fn parse_html_table(inner: &str) -> Option<Block> {
    let mut header: Vec<Vec<InlineRun>> = Vec::new();
    let mut rows: Vec<Vec<Vec<InlineRun>>> = Vec::new();
    let mut align: Vec<TableAlign> = Vec::new();

    let mut pos = 0usize;
    let bytes = inner.as_bytes();
    while pos < bytes.len() {
        if bytes[pos] == b'<'
            && let Some((tag, len)) = parse_tag(&inner[pos..])
            && !tag.is_closing
            && tag.name == "tr"
        {
            let tr_start = pos + len;
            let helper = HtmlBlockParser {
                input: inner,
                pos: tr_start,
            };
            let (tr_end, after_tr) = helper
                .find_balanced_close("tr", tr_start)
                .unwrap_or((inner.len(), inner.len()));
            let (cells, row_aligns, is_header_row) = parse_html_tr(&inner[tr_start..tr_end]);
            if !cells.is_empty() {
                if align.len() < row_aligns.len() {
                    align.resize(row_aligns.len(), TableAlign::Left);
                }
                for (col, cell_align) in row_aligns.into_iter().enumerate() {
                    if let Some(a) = cell_align {
                        align[col] = a;
                    }
                }
                if header.is_empty() && is_header_row {
                    header = cells;
                } else {
                    rows.push(cells);
                }
            }
            pos = after_tr;
            continue;
        }
        pos += 1;
    }

    if header.is_empty() && rows.is_empty() {
        return None;
    }
    Some(Block::Table {
        header,
        rows,
        align,
    })
}

fn parse_html_tr(inner: &str) -> (Vec<Vec<InlineRun>>, Vec<Option<TableAlign>>, bool) {
    let mut cells = Vec::new();
    let mut aligns = Vec::new();
    let mut all_th = true;
    let mut pos = 0usize;
    let bytes = inner.as_bytes();
    while pos < bytes.len() {
        if bytes[pos] == b'<'
            && let Some((tag, len)) = parse_tag(&inner[pos..])
            && !tag.is_closing
            && matches!(tag.name.as_str(), "th" | "td")
        {
            if tag.name != "th" {
                all_th = false;
            }
            let cell_start = pos + len;
            let helper = HtmlBlockParser {
                input: inner,
                pos: cell_start,
            };
            let (cell_end, after_cell) = helper
                .find_balanced_close(&tag.name, cell_start)
                .unwrap_or((inner.len(), inner.len()));
            let runs = parse_inline_html_runs(&inner[cell_start..cell_end]);
            cells.push(runs);
            aligns.push(tag.table_align());
            pos = after_cell;
            continue;
        }
        pos += 1;
    }
    let is_header = !cells.is_empty() && all_th;
    (cells, aligns, is_header)
}

fn parse_html_dl(inner: &str) -> Vec<DefinitionItem> {
    let mut items: Vec<DefinitionItem> = Vec::new();
    let mut pos = 0usize;
    let bytes = inner.as_bytes();
    while pos < bytes.len() {
        if bytes[pos] == b'<'
            && let Some((tag, len)) = parse_tag(&inner[pos..])
            && !tag.is_closing
            && matches!(tag.name.as_str(), "dt" | "dd")
        {
            let content_start = pos + len;
            let helper = HtmlBlockParser {
                input: inner,
                pos: content_start,
            };
            let (content_end, after_close) = helper
                .find_balanced_close(&tag.name, content_start)
                .unwrap_or((inner.len(), inner.len()));
            let body = inner[content_start..content_end].trim();
            if tag.name == "dt" {
                let term = parse_inline_html_runs(body);
                items.push(DefinitionItem {
                    term,
                    definitions: Vec::new(),
                });
            } else {
                let def_blocks = parse_html_fragment_blocks(body);
                if let Some(last) = items.last_mut() {
                    last.definitions.extend(def_blocks);
                } else {
                    items.push(DefinitionItem {
                        term: Vec::new(),
                        definitions: def_blocks,
                    });
                }
            }
            pos = after_close;
            continue;
        }
        pos += 1;
    }
    items
}

fn parse_picture_inner(inner: &str, link: Option<String>) -> Option<ImageItem> {
    let mut dark_url: Option<String> = None;
    let mut light_url: Option<String> = None;
    let mut fallback: Option<ImageItem> = None;

    let mut pos = 0usize;
    let bytes = inner.as_bytes();
    while pos < bytes.len() {
        if bytes[pos] == b'<' {
            if let Some(comment_len) = parse_comment(&inner[pos..]) {
                pos += comment_len;
                continue;
            }
            if let Some((tag, len)) = parse_tag(&inner[pos..]) {
                if !tag.is_closing {
                    match tag.name.as_str() {
                        "source" => {
                            if let Some((prefers_dark, srcset)) = parse_picture_source(&tag) {
                                match prefers_dark {
                                    Some(true) if dark_url.is_none() => dark_url = Some(srcset),
                                    Some(false) if light_url.is_none() => light_url = Some(srcset),
                                    _ => {}
                                }
                            }
                        }
                        "img" => {
                            fallback = image_from_tag(&tag, link.clone());
                        }
                        _ => {}
                    }
                }
                pos += len;
                continue;
            }
        }
        pos += 1;
    }

    let mut image = fallback.or_else(|| {
        let url = dark_url.clone().or_else(|| light_url.clone())?;
        Some(ImageItem {
            url,
            alt: String::new(),
            title: None,
            link,
            width: None,
            height: None,
            dark_url: None,
            light_url: None,
            theme_only: None,
        })
    })?;
    if dark_url.is_some() {
        image.dark_url = dark_url;
    }
    if light_url.is_some() {
        image.light_url = light_url;
    }
    Some(image)
}

/// Parse an inline HTML snippet (which may contain inline tags, `<img>`, `<picture>`,
/// `<br>`, and entities) into [`InlinePiece`]s, then split into blocks.
fn parse_inline_html_blocks(input: &str) -> Vec<Block> {
    let pieces = parse_inline_html_pieces(input);
    super::parser::pieces_into_blocks(super::parser::merge_pieces(pieces))
}

/// Parse an inline HTML snippet into flattened [`InlineRun`]s.
pub fn parse_inline_html_runs(input: &str) -> Vec<InlineRun> {
    let pieces = parse_inline_html_pieces(input);
    super::parser::pieces_into_runs(super::parser::merge_pieces(pieces))
}

fn parse_inline_html_pieces(input: &str) -> Vec<InlinePiece> {
    let mut pieces = Vec::new();
    let mut style_stack: Vec<(String, InlineStyle)> = Vec::new();
    let mut style = InlineStyle::default();
    let mut pos = 0usize;
    let bytes = input.as_bytes();

    while pos < bytes.len() {
        if bytes[pos] == b'<' {
            if let Some(comment_len) = parse_comment(&input[pos..]) {
                pos += comment_len;
                continue;
            }
            if let Some((tag, len)) = parse_tag(&input[pos..]) {
                if !tag.is_closing && tag.name == "picture" {
                    let helper = HtmlBlockParser {
                        input,
                        pos: pos + len,
                    };
                    let (inner_end, after_close) = helper
                        .find_balanced_close("picture", pos + len)
                        .unwrap_or((input.len(), input.len()));
                    if let Some(image) =
                        parse_picture_inner(&input[pos + len..inner_end], style.link.clone())
                    {
                        pieces.push(InlinePiece::Image(image));
                    }
                    pos = after_close;
                    continue;
                }
                match classify_inline_html(&input[pos..pos + len], style.link.as_deref()) {
                    InlineHtmlAction::Ignore => {}
                    InlineHtmlAction::Break => {
                        pieces.push(InlinePiece::Run(InlineRun {
                            text: "\n".to_owned(),
                            style: style.clone(),
                        }));
                    }
                    InlineHtmlAction::Image(item) => {
                        pieces.push(InlinePiece::Image(item));
                    }
                    InlineHtmlAction::StyleOpen {
                        tag: tag_name,
                        style: delta,
                    } => {
                        style_stack.push((tag_name, style.clone()));
                        delta.apply(&mut style);
                    }
                    InlineHtmlAction::StyleClose(tag_name) => {
                        if let Some(idx) =
                            style_stack.iter().rposition(|(name, _)| name == &tag_name)
                        {
                            style = style_stack[idx].1.clone();
                            style_stack.truncate(idx);
                        }
                    }
                    InlineHtmlAction::PictureOpen
                    | InlineHtmlAction::PictureSource { .. }
                    | InlineHtmlAction::PictureClose => {}
                    InlineHtmlAction::Literal => {
                        pieces.push(InlinePiece::Run(InlineRun {
                            text: input[pos..pos + len].to_owned(),
                            style: style.clone(),
                        }));
                    }
                }
                pos += len;
                continue;
            }
        }

        // Consume plain text until next `<`.
        let start = pos;
        pos += 1;
        while pos < bytes.len() && bytes[pos] != b'<' {
            pos += 1;
        }
        let raw_chunk = &input[start..pos];
        let decoded = decode_entities(raw_chunk);
        // Collapse HTML source whitespace runs (newlines + indentation) inside
        // block HTML fragments into single spaces, matching HTML rendering.
        let collapsed = collapse_html_whitespace(&decoded);
        if !collapsed.is_empty() {
            pieces.push(InlinePiece::Run(InlineRun {
                text: collapsed,
                style: style.clone(),
            }));
        }
    }

    // Trim leading/trailing pure whitespace runs produced by HTML formatting indentation.
    while let Some(InlinePiece::Run(first)) = pieces.first_mut() {
        let trimmed = first.text.trim_start_matches(' ');
        if trimmed.is_empty() {
            pieces.remove(0);
        } else {
            if trimmed.len() != first.text.len() {
                first.text = trimmed.to_owned();
            }
            break;
        }
    }
    while let Some(InlinePiece::Run(last)) = pieces.last_mut() {
        let trimmed = last.text.trim_end_matches(' ');
        if trimmed.is_empty() {
            pieces.pop();
        } else {
            if trimmed.len() != last.text.len() {
                last.text = trimmed.to_owned();
            }
            break;
        }
    }

    pieces
}

fn collapse_html_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_ws = false;
    for ch in text.chars() {
        if matches!(ch, ' ' | '\t' | '\n' | '\r') {
            if !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else {
            out.push(ch);
            in_ws = false;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_named_and_numeric_entities() {
        assert_eq!(
            decode_entities("a &amp; b &lt;c&gt; &quot;d&quot;"),
            "a & b <c> \"d\""
        );
        assert_eq!(decode_entities("&#65; &#x1F680; &mdash;"), "A 🚀 —");
        assert_eq!(decode_entities("plain text"), Cow::Borrowed("plain text"));
    }

    #[test]
    fn preserves_disallowed_and_unknown_tags_literally() {
        assert!(matches!(
            classify_inline_html("<script>", None),
            InlineHtmlAction::Literal
        ));
        assert!(matches!(
            classify_inline_html("<T>", None),
            InlineHtmlAction::Literal
        ));
        assert!(matches!(
            classify_inline_html("<your-token>", None),
            InlineHtmlAction::Literal
        ));
        assert!(parse_html_block("<script>alert(1)</script>").is_none());
        assert!(parse_html_block("<style>body { color: red; }</style>").is_none());
    }

    #[test]
    fn parses_picture_with_dark_and_light_sources() {
        let html = r#"<picture>
          <source media="(prefers-color-scheme: dark)" srcset="dark.png">
          <source media="(prefers-color-scheme: light)" srcset="light.png">
          <img alt="Logo" src="fallback.png" width="240">
        </picture>"#;
        let tokens = parse_html_block(html).expect("picture should parse");
        assert_eq!(tokens.len(), 1);
        let HtmlBlockToken::Block(Block::Image(img)) = &tokens[0] else {
            panic!("expected image, got {tokens:?}");
        };
        assert_eq!(img.url, "fallback.png");
        assert_eq!(img.dark_url.as_deref(), Some("dark.png"));
        assert_eq!(img.light_url.as_deref(), Some("light.png"));
        assert_eq!(img.alt, "Logo");
        assert_eq!(img.width, Some(240.0));
    }
}
