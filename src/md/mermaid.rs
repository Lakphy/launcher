//! Bounded native Mermaid diagram workers.
//!
//! Frames only look up immutable results from a UI-thread `RefCell` store;
//! neither Mermaid parsing/layout nor SVG rasterization ever runs on the UI
//! thread. All SVG output is generated in pure Rust via `mermaid-rs-renderer`
//! and rasterized off-thread through GPUI's native `SvgRenderer` (which already
//! loads our bundled Google Sans + Noto Sans SC + emoji fonts).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use gpui::{App, EntityId, Global, RenderImage, SvgRenderer};
use mermaid_rs_renderer::{
    LayoutConfig, RenderOptions, Theme as MermaidTheme, compute_layout, measure_svg_dimensions,
    parse_mermaid_strict, render_svg,
};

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
                entry.bytes = result
                    .as_ref()
                    .map_or(0, |r| r.image.as_bytes(0).map_or(0, |b| b.len()));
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
        let renderer = cx.svg_renderer();
        let task = cx.background_executor().spawn(async move {
            batch
                .into_iter()
                .map(|key| {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        render_key(&key, &renderer).ok().map(Arc::new)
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
    let font_family =
        "\"Google Sans\", \"Noto Sans SC\", -apple-system, \"PingFang SC\", sans-serif".to_owned();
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

fn render_key(key: &Key, renderer: &SvgRenderer) -> anyhow::Result<Rendered> {
    let (svg, width, height) = render_svg_source(&key.source, key.is_dark)?;

    // GPUI's `SvgRenderer::render_single_frame` already applies 2x supersampling
    // (`SMOOTH_SVG_SCALE_FACTOR`), so clamp `effective_scale` when a huge diagram
    // would otherwise exceed GPU texture dimensions or the pixel budget.
    let display_scale = f32::from_bits(key.scale);
    let max_dim_scale = (MAX_RASTER_DIM / 2.0) / width.max(height).max(1.0);
    let max_area_scale = ((MAX_RASTER_PIXELS / 4.0) / ((width as f64) * (height as f64)).max(1.0))
        .sqrt() as f32;
    let effective_scale = display_scale.min(max_dim_scale).min(max_area_scale).clamp(0.25, 3.0);

    let image = renderer.render_single_frame(svg.as_bytes(), effective_scale)?;
    Ok(Rendered {
        width,
        height,
        image,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
