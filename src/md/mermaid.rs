//! Bounded native Mermaid diagram workers.
//!
//! Frames only look up immutable results from a UI-thread `RefCell` store;
//! neither Mermaid parsing/layout nor SVG rasterization ever runs on the UI
//! thread. All SVG output is generated in pure Rust via `mermaid-rs-renderer`
//! and rasterized off-thread with Launcher's bundled text faces.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, LazyLock};

use gpui::{App, EntityId, Global, RenderImage};
use mermaid_rs_renderer::{
    LayoutConfig, RenderOptions, Theme as MermaidTheme, compute_layout, measure_svg_dimensions,
    parse_mermaid_strict, render_svg,
};
use resvg::{tiny_skia, usvg};

const MAX_SOURCE_BYTES: usize = 32 * 1024;
const MAX_ENTRIES: usize = 64;
const MAX_CACHE_BYTES: usize = 48 * 1024 * 1024;
const MAX_PENDING: usize = 32;
const WORKERS: usize = 2;
const BATCH_SIZE: usize = 2;
const MAX_RASTER_DIM: f32 = 3840.0;
const MAX_RASTER_PIXELS: f64 = 10_000_000.0;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct Key {
    pub source: Arc<str>,
    pub is_dark: bool,
    scale: u32,
}

impl Key {
    pub fn new(source: Arc<str>, is_dark: bool, scale: f32) -> Self {
        Self {
            source,
            is_dark,
            scale: scale.clamp(1.0, 3.0).to_bits(),
        }
    }
}

pub(super) struct Rendered {
    /// Logical SVG width in CSS pixels.
    pub width: f32,
    /// Logical SVG height in CSS pixels.
    pub height: f32,
    pub image: Arc<RenderImage>,
    svg: String,
    raster_scale: f32,
}

impl Rendered {
    /// Refine the existing SVG once for fullscreen inspection, within the
    /// same texture and pixel budgets as the transcript.
    pub(super) fn preview_image(&self) -> Option<Arc<RenderImage>> {
        let size = self.image.size(0);
        // Raster dimensions round down. Use their upper bounds when budgeting.
        let (w, h) = (size.width.0 as f32 + 1.0, size.height.0 as f32 + 1.0);
        let factor = (MAX_RASTER_DIM / w.max(h)).min((MAX_RASTER_PIXELS as f32 / (w * h)).sqrt());
        if factor <= 1.05 {
            return None;
        }
        rasterize_diagram(&self.svg, self.raster_scale * factor).ok()
    }
}

pub(super) enum Lookup {
    Pending,
    Ready(Arc<Rendered>),
    Failed,
}

enum State {
    Pending(HashSet<EntityId>),
    /// Failures are cached too so malformed syntax never retries every frame.
    Ready(Option<Arc<Rendered>>),
}

struct Entry {
    state: State,
    touched: u64,
    bytes: usize,
}

#[derive(Default)]
struct Cache {
    entries: HashMap<Key, Entry>,
    queue: VecDeque<Key>,
    waiting: HashSet<EntityId>,
    clock: u64,
    bytes: usize,
    active: usize,
    pending: usize,
    retired: Vec<Arc<RenderImage>>,
}

// Interior mutability keeps cache hits free of GPUI global-observer churn.
// Owned strictly by the UI thread; never takes a blocking lock.
#[derive(Default)]
struct Store(RefCell<Cache>);
impl Global for Store {}

impl Cache {
    fn request(&mut self, key: &Key, view: EntityId) -> Lookup {
        self.clock += 1;
        if let Some(entry) = self.entries.get_mut(key) {
            entry.touched = self.clock;
            return match &mut entry.state {
                State::Pending(views) => {
                    views.insert(view);
                    Lookup::Pending
                }
                State::Ready(Some(rendered)) => Lookup::Ready(rendered.clone()),
                State::Ready(None) => Lookup::Failed,
            };
        }
        if key.source.trim().is_empty() || key.source.len() > MAX_SOURCE_BYTES {
            return Lookup::Failed;
        }
        if self.pending >= MAX_PENDING {
            self.waiting.insert(view);
            return Lookup::Pending;
        }
        self.entries.insert(
            key.clone(),
            Entry {
                state: State::Pending(HashSet::from([view])),
                touched: self.clock,
                bytes: 0,
            },
        );
        self.queue.push_back(key.clone());
        self.pending += 1;
        self.trim();
        Lookup::Pending
    }

    fn trim(&mut self) {
        while self.entries.len() > MAX_ENTRIES || self.bytes > MAX_CACHE_BYTES {
            let oldest = self
                .entries
                .iter()
                .filter(|(_, entry)| matches!(entry.state, State::Ready(_)))
                .min_by_key(|(_, entry)| entry.touched)
                .map(|(key, _)| key.clone());
            let Some(key) = oldest else { break };
            let entry = self.entries.remove(&key).unwrap();
            self.bytes -= entry.bytes;
            if let State::Ready(Some(rendered)) = entry.state {
                self.retired.push(rendered.image.clone());
            }
        }
    }

    fn complete(&mut self, results: Vec<(Key, Option<Arc<Rendered>>)>) -> HashSet<EntityId> {
        let mut notify = std::mem::take(&mut self.waiting);
        for (key, result) in results {
            if let Some(entry) = self.entries.get_mut(&key) {
                let State::Pending(views) = &mut entry.state else {
                    continue;
                };
                notify.extend(views.drain());
                entry.bytes = result.as_ref().map_or(0, |r| {
                    r.svg.len() + r.image.as_bytes(0).map_or(0, |b| b.len())
                });
                self.bytes += entry.bytes;
                entry.state = State::Ready(result);
                self.pending -= 1;
            }
        }
        self.trim();
        notify
    }
}

/// Look up or enqueue a Mermaid diagram for background rendering.
/// Notifies `view` once the background worker finishes rasterizing it.
pub(super) fn request(key: &Key, view: EntityId, cx: &mut App) -> Lookup {
    if !cx.has_global::<Store>() {
        cx.set_global(Store::default());
    }
    let result = cx.global::<Store>().0.borrow_mut().request(key, view);
    retire_images(cx);
    pump(cx);
    result
}

fn retire_images(cx: &mut App) {
    let images = std::mem::take(&mut cx.global::<Store>().0.borrow_mut().retired);
    if !images.is_empty() {
        cx.defer(move |cx| {
            for image in images {
                cx.drop_image(image, None);
            }
        });
    }
}

fn pump(cx: &mut App) {
    loop {
        let batch = {
            let mut cache = cx.global::<Store>().0.borrow_mut();
            if cache.active >= WORKERS || cache.queue.is_empty() {
                return;
            }
            cache.active += 1;
            let count = BATCH_SIZE.min(cache.queue.len());
            cache.queue.drain(..count).collect::<Vec<_>>()
        };
        let task = cx.background_executor().spawn(async move {
            batch
                .into_iter()
                .map(|key| {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        render_key(&key).ok().map(Arc::new)
                    }))
                    .ok()
                    .flatten();
                    (key, result)
                })
                .collect()
        });
        cx.spawn(async move |cx| {
            let results = task.await;
            let _ = cx.update(|cx| {
                let mut cache = cx.global::<Store>().0.borrow_mut();
                cache.active -= 1;
                let views = cache.complete(results);
                drop(cache);
                for view in views {
                    cx.notify(view);
                }
                retire_images(cx);
                pump(cx);
            });
        })
        .detach();
    }
}

/// Launcher-harmonized Mermaid theme using our bundled Google Sans + Noto Sans SC
/// font stack and calm, legible dark/light palettes.
pub(super) fn launcher_theme(is_dark: bool) -> MermaidTheme {
    let font_family = format!(
        r#""{}", "{}", -apple-system, "PingFang SC", sans-serif"#,
        crate::assets::SANS_FONT_FAMILY,
        crate::assets::CJK_FONT_FAMILY
    );
    if is_dark {
        let mut theme = MermaidTheme::dark();
        theme.font_family = font_family;
        theme.font_size = 13.5;
        theme.background = "#141416".to_owned();
        theme.primary_color = "#222226".to_owned();
        theme.primary_text_color = "#E6E7EA".to_owned();
        theme.primary_border_color = "#52525B".to_owned();
        theme.line_color = "#9AA0A6".to_owned();
        theme.secondary_color = "#2A2A30".to_owned();
        theme.tertiary_color = "#1B1B1E".to_owned();
        theme.edge_label_background = "#1B1B1E".to_owned();
        theme.cluster_background = "#1B1B1E".to_owned();
        theme.cluster_border = "#3F3F46".to_owned();
        theme.sequence_actor_fill = "#222226".to_owned();
        theme.sequence_actor_border = "#52525B".to_owned();
        theme.sequence_actor_line = "#71717A".to_owned();
        theme.sequence_note_fill = "#2B261C".to_owned();
        theme.sequence_note_border = "#856A2B".to_owned();
        theme.sequence_activation_fill = "#2E2E36".to_owned();
        theme.sequence_activation_border = "#71717A".to_owned();
        theme.text_color = "#E6E7EA".to_owned();
        theme.git_colors = [
            "#8AB4F8", "#81C995", "#C58AF9", "#FDD663", "#F28B82", "#78D9EC", "#F6AEA9",
            "#A8DAB5",
        ]
        .map(str::to_owned);
        theme.git_inv_colors = [
            "#141416", "#141416", "#141416", "#141416", "#141416", "#141416", "#141416",
            "#141416",
        ]
        .map(str::to_owned);
        theme.git_branch_label_colors = [
            "#141416", "#141416", "#141416", "#141416", "#141416", "#141416", "#141416",
            "#141416",
        ]
        .map(str::to_owned);
        theme.git_commit_label_color = "#E6E7EA".to_owned();
        theme.git_commit_label_background = "#26262B".to_owned();
        theme.git_tag_label_color = "#E6E7EA".to_owned();
        theme.git_tag_label_background = "#2A2A30".to_owned();
        theme.git_tag_label_border = "#52525B".to_owned();
        theme.pie_colors = [
            "#8AB4F8", "#81C995", "#C58AF9", "#FDD663", "#F28B82", "#78D9EC", "#669DF6",
            "#5BB974", "#AF5CF7", "#FCC934", "#EE675C", "#4ECDE6",
        ]
        .map(str::to_owned);
        theme.pie_title_text_color = "#E6E7EA".to_owned();
        theme.pie_section_text_color = "#141416".to_owned();
        theme.pie_legend_text_color = "#E6E7EA".to_owned();
        theme.pie_stroke_color = "#141416".to_owned();
        theme.pie_outer_stroke_color = "#3F3F46".to_owned();
        theme.pie_opacity = 0.90;
        theme
    } else {
        let mut theme = MermaidTheme::modern();
        theme.font_family = font_family;
        theme.font_size = 13.5;
        theme.background = "#FAFAFA".to_owned();
        theme.primary_color = "#FFFFFF".to_owned();
        theme.primary_text_color = "#1F1F1F".to_owned();
        theme.primary_border_color = "#CBD5E1".to_owned();
        theme.line_color = "#64748B".to_owned();
        theme.secondary_color = "#F4F4F5".to_owned();
        theme.tertiary_color = "#FFFFFF".to_owned();
        theme.edge_label_background = "#FAFAFA".to_owned();
        theme.cluster_background = "#F4F4F5".to_owned();
        theme.cluster_border = "#D4D4D8".to_owned();
        theme.sequence_actor_fill = "#FFFFFF".to_owned();
        theme.sequence_actor_border = "#CBD5E1".to_owned();
        theme.sequence_actor_line = "#94A3B8".to_owned();
        theme.sequence_note_fill = "#FEF9C3".to_owned();
        theme.sequence_note_border = "#EAB308".to_owned();
        theme.sequence_activation_fill = "#E4E4E7".to_owned();
        theme.sequence_activation_border = "#A1A1AA".to_owned();
        theme.text_color = "#1F1F1F".to_owned();
        theme.pie_colors = [
            "#1A73E8", "#1E8E3E", "#9334E6", "#F9AB00", "#D93025", "#12B5CB", "#4285F4",
            "#34A853", "#A142F4", "#FBBC04", "#EA4335", "#24C1E0",
        ]
        .map(str::to_owned);
        theme.pie_title_text_color = "#1F1F1F".to_owned();
        theme.pie_section_text_color = "#FFFFFF".to_owned();
        theme.pie_legend_text_color = "#1F1F1F".to_owned();
        theme.pie_stroke_color = "#FAFAFA".to_owned();
        theme.pie_outer_stroke_color = "#D4D4D8".to_owned();
        theme.pie_opacity = 0.88;
        theme
    }
}

/// Pure-Rust Mermaid parse + layout + SVG generation. Returns `(svg, logical_width, logical_height)`.
pub(super) fn render_svg_source(source: &str, is_dark: bool) -> anyhow::Result<(String, f32, f32)> {
    anyhow::ensure!(
        !source.trim().is_empty() && source.len() <= MAX_SOURCE_BYTES,
        "mermaid source limit"
    );
    let parsed = parse_mermaid_strict(source).map_err(|err| anyhow::anyhow!("{err}"))?;
    let options = RenderOptions {
        theme: launcher_theme(is_dark),
        layout: LayoutConfig::default(),
    };
    let layout = compute_layout(&parsed.graph, &options.theme, &options.layout);
    let dims = measure_svg_dimensions(&layout, &options.layout, None);
    let svg = render_svg(&layout, &options.theme, &options.layout);
    anyhow::ensure!(
        dims.width.is_finite()
            && dims.height.is_finite()
            && dims.width > 0.0
            && dims.height > 0.0,
        "invalid mermaid dimensions"
    );
    Ok((svg, dims.width, dims.height))
}

// GPUI's SVG resolver looks up Zed-specific asset paths. Resolve diagram text
// with Launcher's own faces for both thumbnail and fullscreen rasterization.
// This shared database is initialized only on a diagram worker.
static DIAGRAM_SVG_OPTIONS: LazyLock<usvg::Options<'static>> = LazyLock::new(|| {
    let mut options = usvg::Options {
        font_family: crate::assets::SANS_FONT_FAMILY.to_owned(),
        // Mixed labels keep their Latin ligatures when Han glyphs need fallback.
        preserve_font_clusters: true,
        ..Default::default()
    };
    let fonts = options.fontdb_mut();
    for bytes in crate::assets::bundled_text_fonts() {
        fonts.load_font_source(usvg::fontdb::Source::Binary(Arc::new(bytes)));
    }
    fonts.load_system_fonts();
    fonts.set_sans_serif_family(crate::assets::SANS_FONT_FAMILY);
    fonts.set_monospace_family(crate::assets::MONO_FONT_FAMILY);
    // usvg's generic fallback uses the first matching glyph. Prefer the
    // platform's emoji faces for emoji presentation and match the CJK weight
    // to the surrounding span before trying the rest of the system database.
    let emoji = regex::Regex::new(r"\p{Emoji_Presentation}").unwrap();
    let emoji_faces: Vec<_> = [
        "Apple Color Emoji",
        ".AppleColorEmojiUI",
        "Segoe UI Emoji",
        "Noto Color Emoji",
        "Emoji One",
        "Twitter Color Emoji",
        "JoyPixels",
        "Segoe UI Symbol",
    ]
    .iter()
    .filter_map(|name| {
        fonts.query(&usvg::fontdb::Query {
            families: &[usvg::fontdb::Family::Name(name)],
            ..Default::default()
        })
    })
    .collect();
    let system_fallback = usvg::FontResolver::default_fallback_selector();
    options.font_resolver.select_fallback = Box::new(move |ch, used, db| {
        let has_glyph = |id| {
            !used.contains(&id)
                && db
                    .with_face_data(id, |bytes, index| {
                        ttf_parser::Face::parse(bytes, index)
                            .ok()
                            .and_then(|face| face.glyph_index(ch))
                            .is_some()
                    })
                    .unwrap_or(false)
        };
        if emoji.is_match(ch.encode_utf8(&mut [0; 4]))
            && let Some(id) = emoji_faces.iter().copied().find(|&id| has_glyph(id))
        {
            return Some(id);
        }
        let base = db.face(*used.first()?)?;
        let cjk = db.query(&usvg::fontdb::Query {
            families: &[usvg::fontdb::Family::Name(crate::assets::CJK_FONT_FAMILY)],
            weight: base.weight,
            ..Default::default()
        });
        cjk.filter(|&id| has_glyph(id))
            .or_else(|| system_fallback(ch, used, db))
    });
    options
});

fn rasterize_diagram(svg: &str, scale: f32) -> anyhow::Result<Arc<RenderImage>> {
    let tree = usvg::Tree::from_str(svg, &DIAGRAM_SVG_OPTIONS)?;
    let size = tree.size();
    let scale = (scale * 2.0)
        .min(MAX_RASTER_DIM / size.width().max(size.height()))
        .min(
            (MAX_RASTER_PIXELS / (f64::from(size.width()) * f64::from(size.height()))).sqrt()
                as f32,
        );
    let width = ((size.width() * scale) as u32).max(1);
    let height = ((size.height() * scale) as u32).max(1);
    let mut pixels = tiny_skia::Pixmap::new(width, height)
        .ok_or_else(|| anyhow::anyhow!("invalid diagram bitmap size"))?;
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixels.as_mut(),
    );
    for pixel in pixels.data_mut().chunks_exact_mut(4) {
        gpui::swap_rgba_pa_to_bgra(pixel);
    }
    let buffer = image::RgbaImage::from_raw(width, height, pixels.take())
        .expect("a pixmap contains four bytes per pixel");
    Ok(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}

fn render_key(key: &Key) -> anyhow::Result<Rendered> {
    let (svg, width, height) = render_svg_source(&key.source, key.is_dark)?;
    let raster_scale = f32::from_bits(key.scale);
    let image = rasterize_diagram(&svg, raster_scale)?;
    Ok(Rendered {
        width,
        height,
        image,
        svg,
        raster_scale,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagram_labels_shape_with_the_bundled_latin_and_chinese_faces() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="20">
            <g font-family="Google Sans, Noto Sans SC"><text id="latin" y="16">A</text>
            <text id="cjk" x="20" y="16">中</text><text id="mixed" x="40" y="16">A中</text>
            <text id="latin-clusters" y="16">office e&#x301;</text>
            <text id="mixed-clusters" y="16">中office e&#x301;文</text>
            <text id="missing" y="16">A&#x10FFFF;中</text></g></svg>"#;
        let tree = usvg::Tree::from_str(svg, &DIAGRAM_SVG_OPTIONS).unwrap();
        let faces = |id| {
            let Some(usvg::Node::Text(label)) = tree.node_by_id(id) else {
                panic!("expected a shaped diagram label");
            };
            label
                .layouted()
                .iter()
                .flat_map(|span| &span.positioned_glyphs)
                .map(|glyph| {
                    (
                        glyph.id,
                        tree.fontdb().face(glyph.font).unwrap().families[0]
                            .0
                            .as_str(),
                    )
                })
                .collect::<Vec<_>>()
        };
        let sans = crate::assets::SANS_FONT_FAMILY;
        let cjk = crate::assets::CJK_FONT_FAMILY;
        let latin = faces("latin");
        let chinese = faces("cjk");
        assert_eq!(latin[0].1, sans);
        assert_eq!(chinese[0].1, cjk);
        assert_eq!(faces("mixed"), [latin[0], chinese[0]]);
        let mixed_clusters = faces("mixed-clusters");
        assert_eq!(mixed_clusters.first().unwrap().1, cjk);
        assert_eq!(mixed_clusters.last().unwrap().1, cjk);
        assert_eq!(
            &mixed_clusters[1..mixed_clusters.len() - 1],
            faces("latin-clusters")
        );
        assert_eq!(faces("missing").last(), Some(&chinese[0]));
    }

    #[test]
    fn mixed_flowchart_nodes_and_edges_use_transcript_fonts() {
        fn labels<'a>(group: &'a usvg::Group, out: &mut Vec<&'a usvg::Text>) {
            for node in group.children() {
                match node {
                    usvg::Node::Group(child) => labels(child, out),
                    usvg::Node::Text(text) => out.push(text),
                    _ => {}
                }
            }
        }

        let source = "flowchart LR\n  A[API接口42] -->|订单ID| B[文件office]";
        let (svg, _, _) = render_svg_source(source, false).unwrap();
        let tree = usvg::Tree::from_str(&svg, &DIAGRAM_SVG_OPTIONS).unwrap();
        let mut nodes = Vec::new();
        labels(tree.root(), &mut nodes);
        for expected in ["API接口42", "订单ID", "文件office"] {
            let label = nodes
                .iter()
                .find(|node| node.chunks().iter().any(|chunk| chunk.text() == expected))
                .unwrap_or_else(|| panic!("missing flowchart label {expected}"));
            let mut shaped = String::new();
            for glyph in label
                .layouted()
                .iter()
                .flat_map(|span| &span.positioned_glyphs)
            {
                let face = tree.fontdb().face(glyph.font).unwrap();
                let family = if glyph.text.is_ascii() {
                    crate::assets::SANS_FONT_FAMILY
                } else {
                    crate::assets::CJK_FONT_FAMILY
                };
                assert_eq!(face.families[0].0, family, "glyph {:?}", glyph.text);
                assert_ne!(glyph.id.0, 0);
                shaped.push_str(&glyph.text);
            }
            assert_eq!(shaped, expected);
        }
    }

    #[test]
    fn renders_common_mermaid_diagram_types_in_dark_and_light_themes() {
        let samples = [
            "flowchart TD\n  A[开始] --> B{判断}\n  B -->|是| C[执行任务]\n  B -->|否| D[结束]",
            "sequenceDiagram\n  Alice->>Bob: Hello Bob!\n  Bob-->>Alice: Hi Alice!",
            "classDiagram\n  Animal <|-- Duck\n  Animal : +int age",
            "stateDiagram-v2\n  [*] --> Idle\n  Idle --> Running : start",
            "erDiagram\n  USER ||--o{ ORDER : places",
            "pie title Languages\n  \"Rust\" : 60\n  \"TypeScript\" : 40",
            "gantt\n  title Roadmap\n  section Core\n  Parser :a1, 2026-01-01, 5d",
            "gitGraph\n  commit\n  branch dev\n  commit\n  checkout main\n  merge dev",
        ];
        for source in samples {
            for is_dark in [false, true] {
                let (svg, width, height) =
                    render_svg_source(source, is_dark).expect("mermaid sample should render");
                assert!(svg.contains("<svg"), "expected svg tag for {source}");
                assert!(
                    !svg.contains("<foreignObject"),
                    "SVG must stay pure SVG without foreignObject for usvg/resvg"
                );
                assert!(width > 10.0 && height > 10.0, "{width}x{height}");
            }
        }
    }

    #[test]
    fn rejects_empty_and_oversized_mermaid_input() {
        assert!(render_svg_source("", false).is_err());
        assert!(render_svg_source("   \n  ", true).is_err());
        assert!(render_svg_source(&"A-->B\n".repeat(10_000), false).is_err());
    }
}
