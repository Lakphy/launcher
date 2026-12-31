//! One measured element for a paragraph containing math, inline code pills, or
//! CJK/Kinsoku prose. Contiguous text segments are shaped once and wrapped with
//! UAX #14 line breaking at O(log N) per visual line so settled frames paint at
//! most one `ShapedLine` per visible visual row (instead of per character/word),
//! with precomputed inline-code pill rects and viewport culling.

use super::*;
use crate::input::inline_tags;
use crate::md::math;
use crate::ui::menu::MenuItem;
use gpui::{
    App, AvailableSpace, Element, ElementId, GlobalElementId, InspectorElementId, LayoutId,
    ShapedLine, Size, TextAlign,
};
use std::sync::Arc;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Debug)]
pub struct MathSpan {
    pub range: Range<usize>,
    pub latex: Arc<str>,
    pub display: bool,
}

#[derive(Debug)]
pub(super) struct TagSpan {
    /// Byte offsets in flattened prose, before any label substitutions.
    pub range: Range<usize>,
    pub tag: Arc<PromptTag>,
    pub run: usize,
}

#[derive(Debug)]
pub struct MathData {
    tags: Vec<TagSpan>,
    selection_text: std::cell::OnceCell<Rc<str>>,
    hovered_tag: Cell<Option<usize>>,
    pressed_tag: Cell<Option<usize>>,
    spans: Vec<MathSpan>,
    cache: RefCell<LayoutCache>,
    active_link: Cell<Option<usize>>,
    owner: Cell<Option<gpui::EntityId>>,
}

impl MathData {
    fn dismiss(
        &self,
        key: &TextKey,
        handler: &PromptTagHandler,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.pressed_tag.set(None);
        if self.hovered_tag.take().is_some() {
            handler(key, PromptTagEvent::Dismiss, window, cx);
        }
    }

    pub(super) fn prose(tags: Vec<TagSpan>) -> Self {
        Self {
            tags,
            ..Self::new(Vec::new())
        }
    }

    pub fn new(spans: Vec<MathSpan>) -> Self {
        Self {
            spans,
            tags: Vec::new(),
            selection_text: Default::default(),
            hovered_tag: Cell::new(None),
            pressed_tag: Cell::new(None),
            cache: RefCell::new(LayoutCache::default()),
            active_link: Cell::new(None),
            owner: Cell::new(None),
        }
    }
}

#[derive(Default, Debug)]
struct LayoutCache {
    style: Option<(f32, f32, f32)>,
    keys: Vec<math::Key>,
    metrics: Vec<Option<math::Metrics>>,
    segments: Vec<Segment>,
    flow: Option<(f32, TextAlign, Rc<Flow>)>,
    intrinsic_flow: Option<Rc<Flow>>,
}

impl FlatText {
    fn prompt_tags(&self) -> &[TagSpan] {
        self.prose_flow.as_ref().map_or(&[], |flow| &flow.tags)
    }
}

impl LayoutCache {
    fn flow(&mut self, width: f32, line_height: f32, alignment: TextAlign) -> Rc<Flow> {
        // Shrink-wrapped bubbles probe intrinsic width before laying out at
        // their final width. Keep both so those probes cannot thrash the cache.
        if !width.is_finite() {
            return self
                .intrinsic_flow
                .get_or_insert_with(|| {
                    Rc::new(arrange(&self.segments, width, line_height, alignment))
                })
                .clone();
        }
        if self
            .flow
            .as_ref()
            .is_none_or(|(previous_width, previous_align, _)| {
                *previous_width != width || *previous_align != alignment
            })
        {
            self.flow = Some((
                width,
                alignment,
                Rc::new(arrange(&self.segments, width, line_height, alignment)),
            ));
        }
        self.flow.as_ref().unwrap().2.clone()
    }
}

#[derive(Clone, Copy, Debug)]
struct BreakPoint {
    /// Byte offset inside the segment's `ShapedLine` (`0 < byte < line.len()`).
    byte: usize,
    /// Cumulative x-advance of bytes `0..byte` in the segment's `ShapedLine`.
    x: f32,
}

#[derive(Clone, Debug)]
enum SegmentContent {
    Text {
        line: ShapedLine,
        breaks: Vec<BreakPoint>,
        glue_prev: bool,
        glue_next: bool,
    },
    Formula(usize),
    Break,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum InlineDecor {
    #[default]
    None,
    Code,
    Tag(usize),
    Kbd,
    Mark,
    Sup,
    Sub,
}

impl InlineDecor {
    fn pill_pad_x(self) -> f32 {
        match self {
            Self::Code => CODE_WASH_PAD_X,
            Self::Kbd => KBD_WASH_PAD_X,
            Self::Mark => MARK_WASH_PAD_X,
            Self::None | Self::Sup | Self::Sub | Self::Tag(_) => 0.0,
        }
    }

    fn has_pill(self) -> bool {
        matches!(self, Self::Tag(_) | Self::Code | Self::Kbd | Self::Mark)
    }

    fn is_inline_box(self) -> bool {
        matches!(self, Self::Tag(_) | Self::Code | Self::Kbd)
    }
}

#[derive(Clone, Debug)]
struct Segment {
    range: Range<usize>,
    content: SegmentContent,
    width: f32,
    ascent: f32,
    descent: f32,
    pill_margin_left: f32,
    pill_margin_right: f32,
    decor: InlineDecor,
    y_offset: f32,
}

#[derive(Debug)]
enum FragmentContent {
    Text(ShapedLine),
    Formula(usize),
}

#[derive(Debug)]
struct Fragment {
    range: Range<usize>,
    content: FragmentContent,
    width: f32,
    ascent: f32,
    descent: f32,
    text_offset_x: f32,
    pill_margin_left: f32,
    pill_margin_right: f32,
    decor: InlineDecor,
    y_offset: f32,
    origin: Point<Pixels>,
    row_top: f32,
    row_height: f32,
}

#[derive(Debug, Default)]
struct Flow {
    fragments: Vec<Fragment>,
    /// Precomputed inline-code pill bounds in flow-local coordinates so paint
    /// never rescans fragments or allocates per frame.
    code_pills: Vec<Bounds<Pixels>>,
    /// Precomputed `<kbd>` keycap pill bounds in flow-local coordinates.
    kbd_pills: Vec<Bounds<Pixels>>,
    /// Precomputed `<mark>` highlight pill bounds in flow-local coordinates.
    mark_pills: Vec<Bounds<Pixels>>,
    /// (tag index, local bounds, first wrapped line) in reading order.
    tag_pills: Vec<(usize, Bounds<Pixels>, bool)>,
    size: Size<Pixels>,
}

#[derive(Clone, Default)]
pub struct Geometry(Rc<RefCell<Option<(Bounds<Pixels>, Rc<Flow>)>>>);

impl Geometry {
    pub fn is_missing(&self) -> bool {
        self.0.borrow().is_none()
    }

    pub fn bounds(&self) -> Bounds<Pixels> {
        self.0
            .borrow()
            .as_ref()
            .map_or_else(Bounds::default, |(bounds, _)| *bounds)
    }

    fn tag_at(&self, position: Point<Pixels>) -> Option<(usize, Bounds<Pixels>)> {
        let frame = self.0.borrow();
        let (bounds, flow) = frame.as_ref()?;
        let local = position - bounds.origin;
        let start = flow
            .tag_pills
            .partition_point(|(_, rect, _)| rect.bottom() < local.y);
        flow.tag_pills[start..]
            .iter()
            .take_while(|(_, rect, _)| rect.top() <= local.y)
            .find(|(_, rect, _)| rect.contains(&local))
            .map(|(index, rect, _)| (*index, Bounds::new(bounds.origin + rect.origin, rect.size)))
    }

    pub(super) fn tag_range_at(&self, position: Point<Pixels>) -> Option<Range<usize>> {
        let (index, _) = self.tag_at(position)?;
        let frame = self.0.borrow();
        let (_, flow) = frame.as_ref()?;
        flow.fragments
            .iter()
            .find(|f| f.decor == InlineDecor::Tag(index))
            .map(|f| f.range.clone())
    }

    fn tag_bounds(&self, index: usize) -> Option<Bounds<Pixels>> {
        let frame = self.0.borrow();
        let (bounds, flow) = frame.as_ref()?;
        let pos = flow.tag_pills.partition_point(|(i, _, _)| *i < index);
        let (i, rect, _) = flow.tag_pills.get(pos)?;
        (*i == index).then(|| Bounds::new(bounds.origin + rect.origin, rect.size))
    }

    fn formula_at(&self, position: Point<Pixels>) -> Option<usize> {
        let frame = self.0.borrow();
        let (bounds, flow) = frame.as_ref()?;
        if !bounds.contains(&position) {
            return None;
        }
        flow.fragments.iter().find_map(|fragment| {
            let FragmentContent::Formula(index) = fragment.content else {
                return None;
            };
            Bounds::new(
                bounds.origin + fragment.origin,
                size(px(fragment.width), px(fragment.ascent + fragment.descent)),
            )
            .contains(&position)
            .then_some(index)
        })
    }

    fn formula_indexes(&self) -> Vec<usize> {
        self.0.borrow().as_ref().map_or_else(Vec::new, |(_, flow)| {
            flow.fragments
                .iter()
                .filter_map(|fragment| match fragment.content {
                    FragmentContent::Formula(index) => Some(index),
                    _ => None,
                })
                .collect()
        })
    }

    pub fn index_for_position(&self, position: Point<Pixels>) -> Result<usize, usize> {
        let frame = self.0.borrow();
        let Some((bounds, flow)) = frame.as_ref() else {
            return Err(0);
        };
        let local = position - bounds.origin;
        let mut best = None;
        for fragment in &flow.fragments {
            let x = f32::from(local.x - fragment.origin.x);
            let y = f32::from(local.y);
            let dy = (fragment.row_top - y).max(0.0)
                + (y - fragment.row_top - fragment.row_height).max(0.0);
            let dx = (-x).max(0.0) + (x - fragment.width).max(0.0);
            let distance = (dy, dx);
            if best
                .as_ref()
                .is_none_or(|(previous, _)| distance < *previous)
            {
                let range = &fragment.range;
                let offset = match &fragment.content {
                    FragmentContent::Text(line)
                        if !matches!(fragment.decor, InlineDecor::Tag(_)) =>
                    {
                        range.start + line.closest_index_for_x(px(x - fragment.text_offset_x))
                    }
                    FragmentContent::Formula(_) | FragmentContent::Text(_) => {
                        if x < fragment.width / 2.0 {
                            range.start
                        } else {
                            range.end
                        }
                    }
                };
                best = Some((distance, offset));
            }
        }
        best.map_or(Err(0), |(_, index)| Ok(index))
    }

    pub fn range_rects(&self, range: &Range<usize>) -> Vec<Bounds<Pixels>> {
        let frame = self.0.borrow();
        let Some((bounds, flow)) = frame.as_ref() else {
            return Vec::new();
        };
        let mut rects: Vec<Bounds<Pixels>> = Vec::new();
        let first = flow
            .fragments
            .partition_point(|fragment| fragment.range.end <= range.start);
        for fragment in flow.fragments[first..]
            .iter()
            .take_while(|fragment| fragment.range.start < range.end)
        {
            let start = range.start.max(fragment.range.start);
            let end = range.end.min(fragment.range.end);
            if start >= end {
                continue;
            }
            let (left, right) = match &fragment.content {
                FragmentContent::Text(line) if !matches!(fragment.decor, InlineDecor::Tag(_)) => {
                    let offset = px(fragment.text_offset_x);
                    (
                        offset + line.x_for_index(start - fragment.range.start),
                        offset + line.x_for_index(end - fragment.range.start),
                    )
                }
                FragmentContent::Formula(_) | FragmentContent::Text(_) => {
                    (px(0.0), px(fragment.width))
                }
            };
            let rect = Bounds::new(
                bounds.origin + point(fragment.origin.x + left, px(fragment.row_top)),
                size(right - left, px(fragment.row_height)),
            );
            if let Some(last) = rects.last_mut()
                && last.top() == rect.top()
                && (f32::from(last.right() - rect.left())).abs() < 0.1
            {
                last.size.width = rect.right() - last.left();
            } else {
                rects.push(rect);
            }
        }
        rects
    }
}

pub(super) fn element(
    flat: Rc<FlatText>,
    data: Rc<MathData>,
    key: TextKey,
    ctx: &Ctx,
    has_math: bool,
    veil_spans: Vec<super::super::veil::VeilSpan>,
) -> AnyElement {
    let geometry = Geometry::default();
    let has_links = !flat.links.is_empty();
    let tag_handler = ctx
        .prompt_tag_handler
        .as_ref()
        .filter(|_| !flat.prompt_tags().is_empty());
    let has_menu = has_math && ctx.math_menu.is_some();

    let body = MathText {
        flat: flat.clone(),
        data: data.clone(),
        key: key.clone(),
        geometry: geometry.clone(),
        selection: ctx.selection.clone(),
        search: ctx.search.clone(),
        palette: *ctx.palette,
        block_break: ctx.take_block_break(),
        veil_spans,
    };

    // Fast stateless path for ordinary prose paragraphs without links or math
    // context menus: avoids per-frame `format!()` allocation and GPUI stateful
    // element ID registration.
    if !has_links && !has_menu && tag_handler.is_none() {
        return div()
            .w_full()
            .min_w_0()
            .cursor(CursorStyle::IBeam)
            .child(body)
            .into_any_element();
    }

    let mut wrapper = div()
        .relative()
        .w_full()
        .min_w_0()
        .cursor(CursorStyle::IBeam);
    if has_links {
        // Keep link activation in source coordinates, exactly like selection.
        // A focused paragraph cycles its links with arrows and opens with Enter.
        let link_flat = flat.clone();
        let handler = ctx.link_handler.clone();
        let hit = geometry.clone();
        let selection = ctx.selection.clone();
        wrapper = wrapper.on_mouse_up(MouseButton::Left, move |event, window, cx| {
            if !hit.bounds().contains(&event.position) || !selection.selection.borrow().is_empty() {
                return;
            }
            let index = hit
                .index_for_position(event.position)
                .unwrap_or_else(|index| index);
            if let Some((_, url)) = link_flat.links.iter().find(|(range, _)| {
                range.contains(&index)
                    && hit
                        .range_rects(range)
                        .iter()
                        .any(|rect| rect.contains(&event.position))
            }) {
                if let Some(handler) = &handler {
                    handler(url, window, cx);
                } else if crate::md::host::external(url) {
                    cx.open_url(url);
                }
            }
        });
    }
    if has_links || tag_handler.is_some() {
        let keys = key.clone();
        let hit = geometry.clone();
        let links = ctx.link_handler.clone();
        let flat = flat.clone();
        let data = data.clone();
        let handler = tag_handler.cloned();
        wrapper = wrapper.on_key_down(move |event, window, cx| {
            let key = event.keystroke.key.as_str();
            if key == "tab" || key == "escape" {
                data.active_link.set(None);
                if let Some(handler) = &handler {
                    data.dismiss(&keys, handler, window, cx);
                }
                if key == "tab" {
                    return;
                }
            } else {
                let targets = flat.prompt_tags();
                let count = targets.len() + flat.links.len();
                let current = data
                    .active_link
                    .get()
                    .map(|i| i + targets.len())
                    .or(data.hovered_tag.get())
                    .unwrap_or(0)
                    .min(count - 1);
                let next = match key {
                    "right" | "down" => (current + 1) % count,
                    "left" | "up" => (current + count - 1) % count,
                    "home" => 0,
                    "end" => count - 1,
                    "enter" | "space" => current,
                    _ => return,
                };
                let activate = matches!(key, "enter" | "space");
                if let Some(span) = targets.get(next) {
                    if let Some(handler) = &handler
                        && let Some(rect) = hit.tag_bounds(next)
                    {
                        data.active_link.set(None);
                        data.hovered_tag.set(Some(next));
                        handler(&keys, PromptTagEvent::Preview(&span.tag, rect), window, cx);
                        if activate {
                            handler(&keys, PromptTagEvent::Open(&span.tag), window, cx);
                        }
                    }
                } else {
                    if let Some(handler) = &handler {
                        data.dismiss(&keys, handler, window, cx);
                    }
                    let index = next - targets.len();
                    data.active_link.set(Some(index));
                    if activate {
                        let url = &flat.links[index].1;
                        if let Some(handler) = &links {
                            handler(url, window, cx);
                        } else if crate::md::host::external(url) {
                            cx.open_url(url);
                        }
                    }
                }
            }
            cx.stop_propagation();
            if let Some(owner) = data.owner.get() {
                cx.notify(owner);
            }
        });
    }
    if has_menu && let Some(menu) = &ctx.math_menu {
        let menu_data = data.clone();
        let hit = geometry.clone();
        let menu = menu.clone();
        wrapper = wrapper.on_mouse_down(MouseButton::Right, move |event, _, _| {
            if let Some(index) = hit.formula_at(event.position) {
                menu.set_context_items(vec![copy_expression_item(
                    menu_data.spans[index].latex.clone(),
                    tr!("common.copy_expression"),
                )]);
            }
            // Bubble to the Markdown/message wrapper so its usual actions
            // remain in the same menu.
        });
        let menu_data = data.clone();
        let hit = geometry.clone();
        let menu = ctx.math_menu.as_ref().unwrap().clone();
        wrapper = wrapper.on_key_down(move |event, window, cx| {
            if event.keystroke.key != "contextmenu"
                && !(event.keystroke.key == "f10" && event.keystroke.modifiers.shift)
            {
                return;
            }
            let indexes = hit.formula_indexes();
            if indexes.is_empty() {
                return;
            }
            let items = if indexes.len() == 1 {
                vec![copy_expression_item(
                    menu_data.spans[indexes[0]].latex.clone(),
                    tr!("common.copy_expression"),
                )]
            } else {
                // Keyboard invocation can choose every expression in this
                // paragraph, without relying on the pointer's position.
                std::iter::once(MenuItem::Header(tr!("common.copy_expression").into()))
                    .chain(indexes.into_iter().map(|index| {
                        let latex = menu_data.spans[index].latex.clone();
                        copy_expression_item(latex.clone(), latex.to_string())
                    }))
                    .collect()
            };
            menu.set_context_items(items);
            menu.open_context_menu(window, cx);
            cx.stop_propagation();
            window.prevent_default();
        });
    }
    wrapper
        .id(SharedString::from(format!(
            "math-{}-{}",
            key.row, key.index
        )))
        .tab_group()
        .tab_index(0)
        .when_some(tag_handler, |element, handler| {
            let handler = handler.clone();
            let selection = ctx.selection.clone();
            element
                .role(gpui::Role::Group)
                .aria_label(flat.text.clone())
                // GPUI normally sends a synthetic hover leave on keypress.
                // It must not clear the tag just selected with the keyboard.
                .hover_listener_mode(gpui::HoverListenerMode::InputModalityIndependent)
                .on_mouse_move({
                    let (hit, data, key, flat, handler) = (
                        geometry.clone(),
                        data.clone(),
                        key.clone(),
                        flat.clone(),
                        handler.clone(),
                    );
                    move |event, window, cx| {
                        let next = (!event.dragging())
                            .then(|| hit.tag_at(event.position))
                            .flatten();
                        if let Some((index, rect)) = next {
                            if data.hovered_tag.replace(Some(index)) != Some(index) {
                                data.active_link.set(None);
                                handler(
                                    &key,
                                    PromptTagEvent::Preview(&flat.prompt_tags()[index].tag, rect),
                                    window,
                                    cx,
                                );
                            }
                        } else {
                            data.dismiss(&key, &handler, window, cx);
                        }
                    }
                })
                .on_hover({
                    let (data, key, handler) = (data.clone(), key.clone(), handler.clone());
                    move |hovered, window, cx| {
                        if !*hovered {
                            data.dismiss(&key, &handler, window, cx);
                        }
                    }
                })
                .on_scroll({
                    let (data, key, handler) = (data.clone(), key.clone(), handler.clone());
                    move |_, window, cx| data.dismiss(&key, &handler, window, cx)
                })
                .on_mouse_down(MouseButton::Left, {
                    let (hit, data) = (geometry.clone(), data.clone());
                    move |event, _, _| {
                        data.pressed_tag
                            .set(hit.tag_at(event.position).map(|(index, _)| index))
                    }
                })
                .on_mouse_up(MouseButton::Left, move |event, window, cx| {
                    if let Some(index) = data.pressed_tag.take()
                        && selection.selection.borrow().is_empty()
                        && geometry
                            .tag_at(event.position)
                            .is_some_and(|(i, _)| i == index)
                    {
                        handler(
                            &key,
                            PromptTagEvent::Open(&flat.prompt_tags()[index].tag),
                            window,
                            cx,
                        );
                    }
                })
        })
        .when(has_links, |element| {
            element.border_1().border_color(gpui::transparent_black())
        })
        .focus_visible(|style| {
            if has_links {
                style.border_color(ctx.palette.accent)
            } else {
                style.bg(ctx.palette.overlay)
            }
        })
        .child(body)
        .into_any_element()
}

fn copy_expression_item(latex: Arc<str>, label: String) -> MenuItem {
    MenuItem::new(label, move |_, cx| {
        cx.write_to_clipboard(ClipboardItem::new_string(latex.to_string()));
    })
}

struct MathText {
    flat: Rc<FlatText>,
    data: Rc<MathData>,
    key: TextKey,
    geometry: Geometry,
    selection: TranscriptSelection,
    search: Option<SearchHighlights>,
    palette: Palette,
    block_break: bool,
    veil_spans: Vec<super::super::veil::VeilSpan>,
}

impl Element for MathText {
    type RequestLayoutState = Vec<Option<Arc<math::Rendered>>>;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }
    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let style = window.text_style();
        let font_size = f32::from(style.font_size.to_pixels(window.rem_size()));
        let line_height = f32::from(
            style
                .line_height
                .to_pixels(px(font_size).into(), window.rem_size()),
        );
        let scale = window.scale_factor();
        let data = &self.data;
        let mut cache = data.cache.borrow_mut();
        if cache.style != Some((font_size, line_height, scale)) {
            cache.style = Some((font_size, line_height, scale));
            cache.keys = data
                .spans
                .iter()
                .map(|span| {
                    math::Key::new(
                        span.latex.clone(),
                        span.display,
                        font_size,
                        scale,
                        self.palette.text,
                    )
                })
                .collect();
            cache.segments.clear();
            cache.flow = None;
            cache.intrinsic_flow = None;
        }
        let images = if cache.keys.is_empty() {
            Vec::new()
        } else {
            math::request(&cache.keys, window.current_view(), cx)
        };
        let metrics_changed = if cache.keys.is_empty() {
            false
        } else {
            let metrics = images
                .iter()
                .map(|image| image.as_ref().map(|image| image.metrics))
                .collect::<Vec<_>>();
            if cache.metrics != metrics {
                cache.metrics = metrics;
                true
            } else {
                false
            }
        };
        if cache.segments.is_empty() || metrics_changed {
            cache.segments = segments(
                &self.flat,
                &data.spans,
                &cache.metrics,
                font_size,
                line_height,
                window,
            );
            cache.flow = None;
            cache.intrinsic_flow = None;
        }
        drop(cache);
        let data_for_layout = self.data.clone();
        let geometry = self.geometry.clone();
        let alignment = if data.spans.len() == 1 && data.spans[0].display {
            TextAlign::Center
        } else {
            style.text_align
        };
        let id =
            window.request_measured_layout(Default::default(), move |known, available, _, _| {
                let width = known
                    .width
                    .or(match available.width {
                        AvailableSpace::Definite(width) => Some(width),
                        _ => None,
                    })
                    .map_or(f32::INFINITY, |width| f32::from(width).max(1.0));
                let mut cache = data_for_layout.cache.borrow_mut();
                let flow = cache.flow(width, line_height, alignment);
                let size = flow.size;
                *geometry.0.borrow_mut() = Some((Bounds::new(point(px(0.0), px(0.0)), size), flow));
                size
            });
        (id, images)
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        _: &mut Window,
        _: &mut App,
    ) {
        if let Some((stored, _)) = self.geometry.0.borrow_mut().as_mut() {
            *stored = bounds;
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        images: &mut Self::RequestLayoutState,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        // GPUI only exposes the rendering view while laying out or painting,
        // not later when the paragraph receives a keyboard event.
        self.data.owner.set(Some(window.current_view()));
        // Always register geometry in document order so drag-selection across a
        // tall message remains continuous even when parts are scrolled away.
        self.selection.registry.borrow_mut().push(RegisteredText {
            key: self.key.clone(),
            text: self
                .data
                .selection_text
                .get_or_init(|| Rc::from(self.flat.text.as_ref()))
                .clone(),
            block_break: self.block_break,
            geometry: TextGeometry::Math(self.geometry.clone()),
        });

        // Skip all paint work for paragraphs completely outside the viewport.
        let clip = window.content_mask().bounds;
        if !bounds.intersects(&clip) {
            return;
        }

        let wash = |rect: Bounds<Pixels>, color: Hsla, radius: f32, window: &mut Window| {
            if rect.intersects(&clip) {
                window.paint_quad(quad(
                    rect,
                    px(radius),
                    color,
                    px(0.0),
                    gpui::transparent_black(),
                    BorderStyle::default(),
                ));
            }
        };

        if let Some((_, flow)) = self.geometry.0.borrow().as_ref() {
            if !flow.tag_pills.is_empty() {
                let theme = Theme::current(cx);
                let hovered = self.data.hovered_tag.get();
                let tags = self.flat.prompt_tags();
                let start = flow
                    .tag_pills
                    .partition_point(|(_, rect, _)| bounds.top() + rect.bottom() < clip.top());
                for &(index, local, first) in &flow.tag_pills[start..] {
                    let rect = Bounds::new(bounds.origin + local.origin, local.size);
                    if rect.top() > clip.bottom() {
                        break;
                    }
                    let tag = &tags[index].tag;
                    inline_tags::paint_tag_row(
                        rect,
                        first.then_some(tag.icon),
                        theme.tag_palette(tag.tone),
                        hovered == Some(index),
                        window,
                        cx,
                    );
                }
            }
            for local_pill in &flow.mark_pills {
                let rect = Bounds::new(bounds.origin + local_pill.origin, local_pill.size);
                if rect.intersects(&clip) {
                    window.paint_quad(quad(
                        rect,
                        px(3.0),
                        self.palette.mark_wash,
                        px(0.0),
                        gpui::transparent_black(),
                        BorderStyle::default(),
                    ));
                }
            }
            for local_pill in &flow.code_pills {
                let rect = Bounds::new(bounds.origin + local_pill.origin, local_pill.size);
                if rect.intersects(&clip) {
                    window.paint_quad(quad(
                        rect,
                        px(CODE_WASH_RADIUS),
                        self.palette.code_wash,
                        px(1.0),
                        self.palette.code_border,
                        BorderStyle::default(),
                    ));
                }
            }
            for local_pill in &flow.kbd_pills {
                let rect = Bounds::new(bounds.origin + local_pill.origin, local_pill.size);
                if rect.intersects(&clip) {
                    // Subtle keycap bottom edge for tactile GitHub `<kbd>` look.
                    let shadow =
                        Bounds::new(point(rect.origin.x, rect.origin.y + px(1.0)), rect.size);
                    window.paint_quad(quad(
                        shadow,
                        px(KBD_WASH_RADIUS),
                        self.palette.border_strong,
                        px(0.0),
                        gpui::transparent_black(),
                        BorderStyle::default(),
                    ));
                    window.paint_quad(quad(
                        rect,
                        px(KBD_WASH_RADIUS),
                        self.palette.inset,
                        px(1.0),
                        self.palette.border_strong,
                        BorderStyle::default(),
                    ));
                }
            }
        }
        if let Some(search) = &self.search {
            for found in search
                .matches
                .iter()
                .filter(|found| found.ordinal == self.key.index)
            {
                let color = if search.active.as_ref() == Some(found) {
                    self.palette.active_search_match
                } else {
                    self.palette.search_match
                };
                for rect in self.geometry.range_rects(&found.range) {
                    wash(rect, color, 2.0, window);
                }
            }
        }
        if let Some(range) = self.selection.selection.borrow().wash_range(&self.key) {
            for rect in self.geometry.range_rects(&range) {
                wash(rect, self.palette.selection, 0.0, window);
            }
        }
        if let Some(index) = self.data.active_link.get()
            && let Some((range, _)) = self.flat.links.get(index)
        {
            for rect in self.geometry.range_rects(range) {
                if rect.intersects(&clip) {
                    window.paint_quad(quad(
                        rect,
                        px(2.0),
                        gpui::transparent_black(),
                        px(1.0),
                        self.palette.accent,
                        BorderStyle::default(),
                    ));
                }
            }
        }
        let has_veil = !self.veil_spans.is_empty();
        if let Some((_, flow)) = self.geometry.0.borrow().as_ref() {
            // Rich user prompts can be many screens tall inside their own scrollable bubble.
            let first = flow.fragments.partition_point(|fragment| {
                bounds.top() + px(fragment.row_top + fragment.row_height) < clip.top()
            });
            for fragment in &flow.fragments[first..] {
                if bounds.top() + px(fragment.row_top) > clip.bottom() {
                    break;
                }
                let origin = bounds.origin + fragment.origin;
                match &fragment.content {
                    FragmentContent::Text(line) => {
                        let text_origin =
                            origin + point(px(fragment.text_offset_x), px(fragment.y_offset));
                        let line_height = px(fragment.ascent + fragment.descent);
                        if !has_veil {
                            let _ = line.paint(
                                text_origin,
                                line_height,
                                TextAlign::Left,
                                None,
                                window,
                                cx,
                            );
                        } else {
                            let local_veil = local_veil_spans(&self.veil_spans, &fragment.range);
                            if local_veil.is_empty() {
                                let _ = line.paint(
                                    text_origin,
                                    line_height,
                                    TextAlign::Left,
                                    None,
                                    window,
                                    cx,
                                );
                            } else {
                                let runs = apply_veil(
                                    RunCursor::new(&self.flat.runs).slice(fragment.range.clone()),
                                    &local_veil,
                                );
                                let veiled = window.text_system().shape_line(
                                    line.text.clone(),
                                    line.font_size,
                                    &runs,
                                    None,
                                );
                                let _ = veiled.paint(
                                    text_origin,
                                    line_height,
                                    TextAlign::Left,
                                    None,
                                    window,
                                    cx,
                                );
                            }
                        }
                    }
                    FragmentContent::Formula(index) => {
                        if let Some(image) = &images[*index] {
                            let image_bounds = Bounds::new(
                                origin,
                                size(px(fragment.width), px(fragment.ascent + fragment.descent)),
                            );
                            let _ = window.paint_image(
                                bounds,
                                image_bounds,
                                Default::default(),
                                image.image.clone(),
                                0,
                                false,
                            );
                        }
                    }
                }
            }
        }
    }
}

fn local_veil_spans(
    veil_spans: &[super::super::veil::VeilSpan],
    range: &Range<usize>,
) -> Vec<super::super::veil::VeilSpan> {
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

fn inline_code_font_size(prose_size: f32) -> f32 {
    ((prose_size * 0.88) * 2.0).round() / 2.0
}

fn inline_kbd_font_size(prose_size: f32) -> f32 {
    ((prose_size * 0.82) * 2.0).round() / 2.0
}

fn inline_script_font_size(prose_size: f32) -> f32 {
    ((prose_size * 0.74) * 2.0).round() / 2.0
}

fn is_opening_glue(ch: char) -> bool {
    matches!(
        ch,
        '(' | '[' | '{' | '（' | '【' | '《' | '「' | '『' | '“' | '‘' | '〈' | '〔'
    )
}

fn is_closing_glue(ch: char) -> bool {
    matches!(
        ch,
        ')' | ']'
            | '}'
            | ','
            | '.'
            | ':'
            | ';'
            | '!'
            | '?'
            | '，'
            | '。'
            | '、'
            | '：'
            | '；'
            | '！'
            | '？'
            | '）'
            | '】'
            | '》'
            | '」'
            | '』'
            | '”'
            | '’'
            | '〉'
            | '〕'
    )
}

/// Segment ranges are visited in source order. Advance once through the
/// source styles instead of walking every run between each pair of tags.
struct RunCursor<'a> {
    runs: &'a [TextRun],
    start: usize,
}

impl<'a> RunCursor<'a> {
    fn new(runs: &'a [TextRun]) -> Self {
        Self { runs, start: 0 }
    }

    fn slice(&mut self, range: Range<usize>) -> Vec<TextRun> {
        let mut result = Vec::new();
        while let Some(run) = self.runs.first() {
            if self.start >= range.end {
                break;
            }
            let end = self.start + run.len;
            let len = end
                .min(range.end)
                .saturating_sub(self.start.max(range.start));
            if len > 0 {
                result.push(TextRun { len, ..run.clone() });
            }
            if end > range.end {
                break;
            }
            self.runs = &self.runs[1..];
            self.start = end;
        }
        result
    }
}

/// Precompute UAX #14 break offsets paired with their exact x-advance inside
/// `line` in a single O(N) sweep (falling back to `x_for_index` only on BiDi
/// runs with non-monotonic glyph indices).
fn compute_breaks(text: &str, line: &ShapedLine) -> Vec<BreakPoint> {
    let mut break_bytes: Vec<usize> = unicode_linebreak::linebreaks(text)
        .filter_map(|(end, _)| (end > 0 && end < text.len()).then_some(end))
        .collect();
    break_bytes.dedup();
    if break_bytes.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::with_capacity(break_bytes.len());
    let mut bi = 0;
    let mut prev_glyph_index = 0usize;
    let mut monotonic = true;

    'outer: for run in &line.runs {
        for glyph in &run.glyphs {
            if glyph.index < prev_glyph_index {
                monotonic = false;
                break 'outer;
            }
            prev_glyph_index = glyph.index;
            while bi < break_bytes.len() && glyph.index >= break_bytes[bi] {
                out.push(BreakPoint {
                    byte: break_bytes[bi],
                    x: f32::from(glyph.position.x),
                });
                bi += 1;
            }
            if bi == break_bytes.len() {
                break 'outer;
            }
        }
    }

    if !monotonic {
        out.clear();
        for byte in break_bytes {
            out.push(BreakPoint {
                byte,
                x: f32::from(line.x_for_index(byte)),
            });
        }
        return out;
    }

    let total_width = f32::from(line.width());
    while bi < break_bytes.len() {
        out.push(BreakPoint {
            byte: break_bytes[bi],
            x: total_width,
        });
        bi += 1;
    }
    out
}

#[derive(Clone)]
enum SpecialSpan {
    Math(usize, Range<usize>),
    Decor(InlineDecor, Range<usize>),
}

impl SpecialSpan {
    fn range(&self) -> &Range<usize> {
        match self {
            Self::Math(_, range) | Self::Decor(_, range) => range,
        }
    }
}

fn segments(
    flat: &FlatText,
    spans: &[MathSpan],
    metrics: &[Option<math::Metrics>],
    font_size: f32,
    line_height: f32,
    window: &mut Window,
) -> Vec<Segment> {
    let mut specials = Vec::with_capacity(
        spans.len()
            + flat.code_ranges.len()
            + flat.kbd_ranges.len()
            + flat.mark_ranges.len()
            + flat.sup_ranges.len()
            + flat.sub_ranges.len(),
    );
    let mut occupied: Vec<Range<usize>> = Vec::new();
    let overlaps = |occupied: &[Range<usize>], candidate: &Range<usize>| {
        occupied
            .iter()
            .any(|existing| existing.start < candidate.end && candidate.start < existing.end)
    };
    for (index, span) in spans.iter().enumerate() {
        occupied.push(span.range.clone());
        specials.push(SpecialSpan::Math(index, span.range.clone()));
    }
    let decor_sources: [(InlineDecor, &[Range<usize>]); 5] = [
        (InlineDecor::Code, &flat.code_ranges),
        (InlineDecor::Kbd, &flat.kbd_ranges),
        (InlineDecor::Mark, &flat.mark_ranges),
        (InlineDecor::Sup, &flat.sup_ranges),
        (InlineDecor::Sub, &flat.sub_ranges),
    ];
    for (decor, ranges) in decor_sources {
        for range in ranges {
            if !range.is_empty() && !overlaps(&occupied, range) {
                occupied.push(range.clone());
                specials.push(SpecialSpan::Decor(decor, range.clone()));
            }
        }
    }
    // The parser only annotates plain runs, so tags cannot overlap a formula
    // or an existing decoration. Do not search the other tags for each one.
    let tags = flat.prompt_tags();
    specials.extend(
        tags.iter()
            .enumerate()
            .map(|(index, tag)| SpecialSpan::Decor(InlineDecor::Tag(index), tag.range.clone())),
    );
    specials.sort_by_key(|span| span.range().start);

    let mut out = Vec::with_capacity(specials.len() * 2 + 1);
    let mut offset = 0;
    let mut runs = RunCursor::new(&flat.runs);
    for special in specials {
        let range = special.range().clone();
        if range.start > offset {
            push_text_segments(
                &mut out,
                &flat.text,
                &mut runs,
                offset..range.start,
                font_size,
                line_height,
                InlineDecor::None,
                0.0,
                0.0,
                0.0,
                window,
            );
        }
        match special {
            SpecialSpan::Math(index, math_range) => {
                if let Some(metrics) = metrics.get(index).copied().flatten() {
                    out.push(Segment {
                        range: math_range.clone(),
                        content: SegmentContent::Formula(index),
                        width: metrics.width,
                        ascent: metrics.ascent,
                        descent: metrics.descent,
                        pill_margin_left: 0.0,
                        pill_margin_right: 0.0,
                        decor: InlineDecor::None,
                        y_offset: 0.0,
                    });
                } else {
                    push_text_segments(
                        &mut out,
                        &flat.text,
                        &mut runs,
                        math_range.clone(),
                        font_size,
                        line_height,
                        InlineDecor::None,
                        0.0,
                        0.0,
                        0.0,
                        window,
                    );
                }
                offset = math_range.end;
            }
            SpecialSpan::Decor(decor, decor_range) => {
                let prev_char = flat.text[..decor_range.start].chars().next_back();
                let next_char = flat.text[decor_range.end..].chars().next();
                let (seg_font_size, margin_left, margin_right, y_offset) = match decor {
                    InlineDecor::Tag(index) => {
                        let span = &tags[index];
                        let label = &span.tag.label;
                        let mut run = flat.runs[span.run].clone();
                        run.len = label.len();
                        // Shape the short label once, keeping the full source range
                        // for selection, find-in-page, and copy.
                        let line = window.text_system().shape_line(
                            label.clone().into(),
                            px(font_size),
                            &[run],
                            None,
                        );
                        let (left, right) = inline_tags::readonly_padding(px(font_size));
                        out.push(Segment {
                            width: f32::from(left + line.width() + right),
                            range: decor_range.clone(),
                            content: SegmentContent::Text {
                                line,
                                breaks: Vec::new(),
                                glue_prev: false,
                                glue_next: false,
                            },
                            ascent: line_height * 0.8,
                            descent: line_height * 0.2,
                            pill_margin_left: f32::from(left),
                            pill_margin_right: f32::from(right),
                            decor,
                            y_offset: 0.0,
                        });
                        offset = decor_range.end;
                        continue;
                    }
                    InlineDecor::Code => {
                        let ml = match prev_char {
                            None => 0.0,
                            Some(c) if c.is_whitespace() => 0.5,
                            Some(_) => CODE_WASH_MARGIN_X,
                        };
                        let mr = match next_char {
                            None => 0.0,
                            Some(c) if c.is_whitespace() => 0.5,
                            Some(_) => CODE_WASH_MARGIN_X,
                        };
                        (inline_code_font_size(font_size), ml, mr, 0.0)
                    }
                    InlineDecor::Kbd => {
                        let ml = match prev_char {
                            None => 0.0,
                            Some(c) if c.is_whitespace() => 1.0,
                            Some(_) => KBD_WASH_MARGIN_X,
                        };
                        let mr = match next_char {
                            None => 0.0,
                            Some(c) if c.is_whitespace() => 1.0,
                            Some(_) => KBD_WASH_MARGIN_X,
                        };
                        (inline_kbd_font_size(font_size), ml, mr, 0.0)
                    }
                    InlineDecor::Mark => (font_size, 0.5, 0.5, 0.0),
                    InlineDecor::Sup => (
                        inline_script_font_size(font_size),
                        0.0,
                        0.0,
                        -font_size * 0.28,
                    ),
                    InlineDecor::Sub => (
                        inline_script_font_size(font_size),
                        0.0,
                        0.0,
                        font_size * 0.16,
                    ),
                    InlineDecor::None => (font_size, 0.0, 0.0, 0.0),
                };
                push_text_segments(
                    &mut out,
                    &flat.text,
                    &mut runs,
                    decor_range.clone(),
                    seg_font_size,
                    line_height,
                    decor,
                    margin_left,
                    margin_right,
                    y_offset,
                    window,
                );
                offset = decor_range.end;
            }
        }
    }
    if offset < flat.text.len() {
        push_text_segments(
            &mut out,
            &flat.text,
            &mut runs,
            offset..flat.text.len(),
            font_size,
            line_height,
            InlineDecor::None,
            0.0,
            0.0,
            0.0,
            window,
        );
    }
    out
}

/// Shape one contiguous text range (prose or decorated inline span), splitting
/// ONLY on hard newlines so CoreText runs once per hard line rather than once
/// per word or CJK character.
#[allow(clippy::too_many_arguments)]
fn push_text_segments(
    out: &mut Vec<Segment>,
    source: &str,
    runs: &mut RunCursor<'_>,
    range: Range<usize>,
    font_size: f32,
    line_height: f32,
    decor: InlineDecor,
    margin_left: f32,
    margin_right: f32,
    y_offset: f32,
    window: &mut Window,
) {
    if range.is_empty() {
        return;
    }
    let first_seg_index = out.len();
    let pad_x = decor.pill_pad_x();
    let mut start = range.start;
    for part in source[range.clone()].split_inclusive('\n') {
        let text = part.trim_end_matches('\n');
        if !text.is_empty() {
            let end = start + text.len();
            let runs = runs.slice(start..end);
            let line = window.text_system().shape_line(
                SharedString::from(text.to_owned()),
                px(font_size),
                &runs,
                None,
            );
            let breaks = compute_breaks(text, &line);
            let (ascent, descent) =
                if decor.is_inline_box() || matches!(decor, InlineDecor::Sup | InlineDecor::Sub) {
                    // Anchor inline boxes and super/subscripts to the prose line
                    // baseline so lines containing them never wobble vertically.
                    (line_height * 0.8, line_height * 0.2)
                } else {
                    let leading = (line_height - f32::from(line.ascent + line.descent)) / 2.0;
                    (
                        f32::from(line.ascent) + leading,
                        f32::from(line.descent) + leading,
                    )
                };
            let glue_next =
                !decor.has_pill() && text.chars().next_back().is_some_and(is_opening_glue);
            let glue_prev = !decor.has_pill() && text.chars().next().is_some_and(is_closing_glue);
            let glyph_width = f32::from(line.width());
            let width = pad_x + glyph_width + pad_x;
            out.push(Segment {
                range: start..end,
                content: SegmentContent::Text {
                    line,
                    breaks,
                    glue_prev,
                    glue_next,
                },
                width,
                ascent,
                descent,
                pill_margin_left: 0.0,
                pill_margin_right: 0.0,
                decor,
                y_offset,
            });
            start = end;
        }
        if part.ends_with('\n') {
            out.push(Segment {
                range: start..start + 1,
                content: SegmentContent::Break,
                width: 0.0,
                ascent: line_height * 0.8,
                descent: line_height * 0.2,
                pill_margin_left: 0.0,
                pill_margin_right: 0.0,
                decor: InlineDecor::None,
                y_offset: 0.0,
            });
            start += 1;
        }
    }

    if decor.has_pill() && out.len() > first_seg_index {
        let last_seg_index = out.len() - 1;
        if let Some(first) = out.get_mut(first_seg_index)
            && first.decor == decor
        {
            first.pill_margin_left = margin_left;
            first.width += margin_left;
        }
        if let Some(last) = out.get_mut(last_seg_index)
            && last.decor == decor
        {
            last.pill_margin_right = margin_right;
            last.width += margin_right;
        }
    }
}

fn leading_atom_width(seg: &Segment) -> f32 {
    match &seg.content {
        SegmentContent::Break => 0.0,
        SegmentContent::Formula(_) => seg.width,
        SegmentContent::Text { line, breaks, .. } => {
            let pad = seg.decor.pill_pad_x();
            if let Some(first_bp) = breaks.first() {
                if seg.decor.has_pill() {
                    seg.pill_margin_left + pad + first_bp.x + pad
                } else {
                    first_bp.x
                }
            } else {
                let glyph_w = f32::from(line.width());
                if seg.decor.has_pill() {
                    seg.pill_margin_left + pad + glyph_w + pad + seg.pill_margin_right
                } else {
                    glyph_w
                }
            }
        }
    }
}

fn segment_is_atomic(seg: &Segment) -> bool {
    match &seg.content {
        SegmentContent::Formula(_) => true,
        SegmentContent::Break => false,
        SegmentContent::Text { breaks, .. } => breaks.is_empty(),
    }
}

/// Width of immediately following segments that must stay glued to the end of
/// `segments[seg_idx]` across code/formula boundaries (e.g. `（` + `code` + `），`).
fn glued_following_width(segments: &[Segment], seg_idx: usize) -> f32 {
    let mut total = 0.0f32;
    let mut k = seg_idx;
    while k + 1 < segments.len() {
        let cur = &segments[k];
        let next = &segments[k + 1];
        if matches!(next.content, SegmentContent::Break) {
            break;
        }
        let cur_glues_next = matches!(
            cur.content,
            SegmentContent::Text {
                glue_next: true,
                ..
            }
        );
        let next_glues_prev = matches!(
            next.content,
            SegmentContent::Text {
                glue_prev: true,
                ..
            }
        );
        if !cur_glues_next && !next_glues_prev {
            break;
        }
        total += leading_atom_width(next);
        if !segment_is_atomic(next) {
            break;
        }
        k += 1;
    }
    total
}

/// Divide-and-conquer split of a `ShapedLine` at ascending original byte
/// offsets `splits`, keeping worst-case work O(N log K) even on huge paragraphs.
fn split_shaped_line_many(
    line: ShapedLine,
    splits: &[usize],
    base_offset: usize,
    out: &mut Vec<ShapedLine>,
) {
    if splits.is_empty() {
        out.push(line);
        return;
    }
    let mid = splits.len() / 2;
    let cut = splits[mid] - base_offset;
    let (left, right) = line.split_at(cut);
    split_shaped_line_many(left, &splits[..mid], base_offset, out);
    split_shaped_line_many(right, &splits[mid + 1..], splits[mid], out);
}

/// Find the largest grapheme boundary strictly greater than `cur_byte` whose
/// advance from `cur_x` fits within `max_text_w` (always consuming at least one
/// grapheme so wrapping terminates on arbitrarily narrow widths).
fn grapheme_split_byte(line: &ShapedLine, cur_byte: usize, cur_x: f32, max_text_w: f32) -> usize {
    let tail = &line.text[cur_byte..];
    let target_x = px(cur_x + max_text_w.max(1.0));
    let mut best = 0usize;
    if let Some(approx) = line.index_for_x(target_x)
        && approx > cur_byte
    {
        let rel_limit = (approx - cur_byte).min(tail.len());
        for (i, grapheme) in tail.grapheme_indices(true) {
            let end = i + grapheme.len();
            if end <= rel_limit {
                best = end;
            } else {
                break;
            }
        }
        if best > 0 && f32::from(line.x_for_index(cur_byte + best)) - cur_x <= max_text_w.max(1.0) {
            // Check if one more grapheme also fits (index_for_x stops at glyph start).
            let mut next_end = best;
            for (i, grapheme) in tail[best..].grapheme_indices(true) {
                let cand = best + i + grapheme.len();
                if f32::from(line.x_for_index(cur_byte + cand)) - cur_x <= max_text_w.max(1.0) {
                    next_end = cand;
                } else {
                    break;
                }
            }
            return cur_byte + next_end;
        }
    }
    // Fallback: consume at least the first grapheme.
    let first_len = tail.graphemes(true).next().map_or(tail.len(), str::len);
    cur_byte + first_len
}

struct PlannedPiece {
    start_byte: usize,
    end_byte: usize,
    x: f32,
    width: f32,
    text_offset_x: f32,
    pill_margin_left: f32,
    pill_margin_right: f32,
}

fn arrange(segments: &[Segment], width: f32, line_height: f32, align: TextAlign) -> Flow {
    let mut flow = Flow::default();
    let mut row_start = 0;
    let mut x = 0.0f32;
    let mut y = 0.0f32;
    let mut ascent = line_height * 0.8;
    let mut descent = line_height * 0.2;
    let mut max_width = 0.0f32;

    let finish_row = |flow: &mut Flow, start: usize, x: f32, y: f32, ascent: f32, descent: f32| {
        let inset = if width.is_finite() {
            match align {
                TextAlign::Center => (width - x).max(0.0) / 2.0,
                TextAlign::Right => (width - x).max(0.0),
                _ => 0.0,
            }
        } else {
            0.0
        };
        for fragment in &mut flow.fragments[start..] {
            fragment.origin.x += px(inset);
            fragment.origin.y = px(y + ascent - fragment.ascent);
            fragment.row_top = y;
            fragment.row_height = ascent + descent;
        }
    };

    let mut pieces_buf: Vec<PlannedPiece> = Vec::new();
    let mut splits_buf: Vec<usize> = Vec::new();
    let mut lines_buf: Vec<ShapedLine> = Vec::new();

    for (seg_idx, seg) in segments.iter().enumerate() {
        match &seg.content {
            SegmentContent::Break => {
                finish_row(&mut flow, row_start, x, y, ascent, descent);
                max_width = max_width.max(x);
                y += ascent + descent;
                row_start = flow.fragments.len();
                x = 0.0;
                ascent = line_height * 0.8;
                descent = line_height * 0.2;
            }
            SegmentContent::Formula(index) => {
                let mut f_width = seg.width;
                let mut f_ascent = seg.ascent;
                let mut f_descent = seg.descent;
                let following_glue = glued_following_width(segments, seg_idx);
                if f_width > width {
                    let scale = width / f_width;
                    f_width = width;
                    f_ascent *= scale;
                    f_descent *= scale;
                }
                let needed = if following_glue > 0.0 && f_width + following_glue <= width {
                    f_width + following_glue
                } else {
                    f_width
                };
                if x > 0.0 && x + needed > width {
                    finish_row(&mut flow, row_start, x, y, ascent, descent);
                    max_width = max_width.max(x);
                    y += ascent + descent;
                    row_start = flow.fragments.len();
                    x = 0.0;
                    ascent = line_height * 0.8;
                    descent = line_height * 0.2;
                }
                ascent = ascent.max(f_ascent);
                descent = descent.max(f_descent);
                flow.fragments.push(Fragment {
                    range: seg.range.clone(),
                    content: FragmentContent::Formula(*index),
                    width: f_width,
                    ascent: f_ascent,
                    descent: f_descent,
                    text_offset_x: 0.0,
                    pill_margin_left: 0.0,
                    pill_margin_right: 0.0,
                    decor: InlineDecor::None,
                    y_offset: 0.0,
                    origin: point(px(x), px(y)),
                    row_top: y,
                    row_height: 0.0,
                });
                x += f_width;
            }
            SegmentContent::Text { line, breaks, .. } => {
                let total_len = line.len();
                if total_len == 0 {
                    continue;
                }
                let total_text_width = f32::from(line.width());
                let following_glue = if width.is_finite() {
                    glued_following_width(segments, seg_idx)
                } else {
                    0.0
                };
                let has_pill = seg.decor.has_pill();
                let pad_x = seg.decor.pill_pad_x();
                let last_bp_x = breaks.last().map_or(0.0, |bp| bp.x);
                let tail_right_extra = if has_pill {
                    pad_x + seg.pill_margin_right
                } else {
                    0.0
                };
                let tail_left_extra = if has_pill {
                    if breaks.is_empty() {
                        seg.pill_margin_left + pad_x
                    } else {
                        pad_x
                    }
                } else {
                    0.0
                };
                let tail_atom_width =
                    tail_left_extra + (total_text_width - last_bp_x) + tail_right_extra;
                let reserve_glue =
                    if following_glue > 0.0 && tail_atom_width + following_glue <= width {
                        following_glue
                    } else {
                        0.0
                    };

                // Fast path: whole segment (+ glued follower) fits on current row.
                let full_left_margin = if has_pill { seg.pill_margin_left } else { 0.0 };
                let full_left_pad = pad_x;
                let full_right_pad = pad_x;
                let full_right_margin = if has_pill { seg.pill_margin_right } else { 0.0 };
                let full_offset_x = full_left_margin + full_left_pad;
                let full_width =
                    full_offset_x + total_text_width + full_right_pad + full_right_margin;

                if !width.is_finite() || x + full_width + reserve_glue <= width {
                    ascent = ascent.max(seg.ascent);
                    descent = descent.max(seg.descent);
                    flow.fragments.push(Fragment {
                        range: seg.range.clone(),
                        content: FragmentContent::Text(line.clone()),
                        width: full_width,
                        ascent: seg.ascent,
                        descent: seg.descent,
                        text_offset_x: full_offset_x,
                        pill_margin_left: full_left_margin,
                        pill_margin_right: full_right_margin,
                        decor: seg.decor,
                        y_offset: seg.y_offset,
                        origin: point(px(x), px(y)),
                        row_top: y,
                        row_height: 0.0,
                    });
                    x += full_width;
                    continue;
                }

                // Multi-line or wrapped path: plan visual-row pieces using O(log N)
                // binary searches over `breaks`, then perform balanced O(N log K)
                // `ShapedLine::split_at`.
                pieces_buf.clear();
                splits_buf.clear();

                let mut cur_byte = 0usize;
                let mut cur_x = 0.0f32;
                let mut bp_cursor = 0usize;
                let mut sim_x = x;

                while cur_byte < total_len {
                    let is_first = cur_byte == 0;
                    let left_margin = if has_pill && is_first {
                        seg.pill_margin_left
                    } else {
                        0.0
                    };
                    let left_pad = pad_x;
                    let text_offset_x = left_margin + left_pad;
                    let rem_text_w = total_text_width - cur_x;
                    let rem_full_w =
                        text_offset_x + rem_text_w + full_right_pad + full_right_margin;

                    if sim_x + rem_full_w + reserve_glue <= width {
                        pieces_buf.push(PlannedPiece {
                            start_byte: cur_byte,
                            end_byte: total_len,
                            x: sim_x,
                            width: rem_full_w,
                            text_offset_x,
                            pill_margin_left: left_margin,
                            pill_margin_right: full_right_margin,
                        });
                        break;
                    }

                    while bp_cursor < breaks.len() && breaks[bp_cursor].byte <= cur_byte {
                        bp_cursor += 1;
                    }

                    let avail = width - sim_x;
                    let mid_right_pad = pad_x;
                    let max_text_w = avail - text_offset_x - mid_right_pad;

                    let fit_count = if max_text_w > 0.0 {
                        breaks[bp_cursor..].partition_point(|bp| bp.x - cur_x <= max_text_w)
                    } else {
                        0
                    };

                    if fit_count > 0 {
                        let chosen = breaks[bp_cursor + fit_count - 1];
                        let piece_w = text_offset_x + (chosen.x - cur_x) + mid_right_pad;
                        pieces_buf.push(PlannedPiece {
                            start_byte: cur_byte,
                            end_byte: chosen.byte,
                            x: sim_x,
                            width: piece_w,
                            text_offset_x,
                            pill_margin_left: left_margin,
                            pill_margin_right: 0.0,
                        });
                        splits_buf.push(chosen.byte);
                        cur_byte = chosen.byte;
                        cur_x = chosen.x;
                        bp_cursor += fit_count;
                        sim_x = 0.0;
                        continue;
                    }

                    if sim_x > 0.0 {
                        // Nothing fits on the remainder of the current row; wrap
                        // to a fresh row and retry the same `cur_byte`. This only
                        // happens before the first piece of a segment because
                        // mid-segment splits reset `sim_x` to 0.0.
                        sim_x = 0.0;
                        finish_row(&mut flow, row_start, x, y, ascent, descent);
                        max_width = max_width.max(x);
                        y += ascent + descent;
                        row_start = flow.fragments.len();
                        x = 0.0;
                        ascent = line_height * 0.8;
                        descent = line_height * 0.2;
                        continue;
                    }

                    // Already at the start of an empty row (`sim_x == 0.0`) and
                    // even the first break chunk exceeds `width`. Fall back to
                    // grapheme-boundary split so long unbroken tokens never
                    // overflow or stall.
                    if rem_full_w <= width {
                        pieces_buf.push(PlannedPiece {
                            start_byte: cur_byte,
                            end_byte: total_len,
                            x: 0.0,
                            width: rem_full_w,
                            text_offset_x,
                            pill_margin_left: left_margin,
                            pill_margin_right: full_right_margin,
                        });
                        break;
                    }

                    let split_byte = grapheme_split_byte(line, cur_byte, cur_x, max_text_w);
                    if split_byte >= total_len {
                        pieces_buf.push(PlannedPiece {
                            start_byte: cur_byte,
                            end_byte: total_len,
                            x: 0.0,
                            width: rem_full_w,
                            text_offset_x,
                            pill_margin_left: left_margin,
                            pill_margin_right: full_right_margin,
                        });
                        break;
                    }

                    let split_x = f32::from(line.x_for_index(split_byte));
                    let piece_w = text_offset_x + (split_x - cur_x) + mid_right_pad;
                    pieces_buf.push(PlannedPiece {
                        start_byte: cur_byte,
                        end_byte: split_byte,
                        x: 0.0,
                        width: piece_w,
                        text_offset_x,
                        pill_margin_left: left_margin,
                        pill_margin_right: 0.0,
                    });
                    splits_buf.push(split_byte);
                    cur_byte = split_byte;
                    cur_x = split_x;
                    sim_x = 0.0;
                }

                lines_buf.clear();
                if splits_buf.is_empty() {
                    lines_buf.push(line.clone());
                } else {
                    split_shaped_line_many(line.clone(), &splits_buf, 0, &mut lines_buf);
                }

                let piece_count = pieces_buf.len();
                for (i, (piece, piece_line)) in
                    pieces_buf.iter().zip(lines_buf.drain(..)).enumerate()
                {
                    ascent = ascent.max(seg.ascent);
                    descent = descent.max(seg.descent);
                    flow.fragments.push(Fragment {
                        range: if matches!(seg.decor, InlineDecor::Tag(_)) {
                            seg.range.clone()
                        } else {
                            (seg.range.start + piece.start_byte)..(seg.range.start + piece.end_byte)
                        },
                        content: FragmentContent::Text(piece_line),
                        width: piece.width,
                        ascent: seg.ascent,
                        descent: seg.descent,
                        text_offset_x: piece.text_offset_x,
                        pill_margin_left: piece.pill_margin_left,
                        pill_margin_right: piece.pill_margin_right,
                        decor: seg.decor,
                        y_offset: seg.y_offset,
                        origin: point(px(piece.x), px(y)),
                        row_top: y,
                        row_height: 0.0,
                    });
                    x = piece.x + piece.width;
                    if i + 1 < piece_count {
                        finish_row(&mut flow, row_start, x, y, ascent, descent);
                        max_width = max_width.max(x);
                        y += ascent + descent;
                        row_start = flow.fragments.len();
                        x = 0.0;
                        ascent = line_height * 0.8;
                        descent = line_height * 0.2;
                    }
                }
            }
        }
    }

    finish_row(&mut flow, row_start, x, y, ascent, descent);
    max_width = max_width.max(x);
    flow.size = size(
        px(if width.is_finite() { width } else { max_width }),
        px(y + ascent + descent),
    );

    // Precompute inline pill rects once per layout width.
    let push_pill = |pills: &mut Vec<Bounds<Pixels>>, rect: Bounds<Pixels>| {
        if let Some(last) = pills.last_mut()
            && (f32::from(last.top() - rect.top())).abs() < 0.5
            && (f32::from(rect.left() - last.right())).abs() < 1.0
        {
            last.size.width = rect.right() - last.left();
        } else {
            pills.push(rect);
        }
    };
    let mut code_pills: Vec<Bounds<Pixels>> = Vec::new();
    let mut kbd_pills: Vec<Bounds<Pixels>> = Vec::new();
    let mut mark_pills: Vec<Bounds<Pixels>> = Vec::new();
    for fragment in &flow.fragments {
        if !fragment.decor.has_pill() {
            continue;
        }
        if let InlineDecor::Tag(index) = fragment.decor {
            let first = fragment.pill_margin_left > 0.0;
            let last = fragment.pill_margin_right > 0.0;
            let row = Bounds::new(
                point(fragment.origin.x, px(fragment.row_top)),
                size(px(fragment.width), px(fragment.row_height)),
            );
            flow.tag_pills
                .push((index, inline_tags::pill_bounds(row, first, last), first));
            continue;
        }
        let pill_left = fragment.origin.x + px(fragment.pill_margin_left);
        let pill_right = fragment.origin.x + px(fragment.width - fragment.pill_margin_right);
        let base_inset = match fragment.decor {
            InlineDecor::Mark => 1.5,
            _ => CODE_WASH_INSET_Y,
        };
        let inset_y = base_inset.min((fragment.row_height - 12.0).max(0.0) / 2.0);
        let top = px(fragment.row_top + inset_y);
        let height = px((fragment.row_height - 2.0 * inset_y).max(1.0));
        let rect = Bounds::new(
            point(pill_left, top),
            size((pill_right - pill_left).max(px(0.0)), height),
        );
        match fragment.decor {
            InlineDecor::Code => push_pill(&mut code_pills, rect),
            InlineDecor::Kbd => push_pill(&mut kbd_pills, rect),
            InlineDecor::Mark => push_pill(&mut mark_pills, rect),
            _ => {}
        }
    }
    flow.code_pills = code_pills;
    flow.kbd_pills = kbd_pills;
    flow.mark_pills = mark_pills;

    flow
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MenuHarness {
        markdown: MarkdownView,
        selection: TranscriptSelection,
        menu: ContextMenuHandle,
        enabled: bool,
    }

    impl gpui::Render for MenuHarness {
        fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
            let palette = Palette::from_theme(&Theme::dark());
            let ctx = Ctx::new(
                "math-menu-test",
                &palette,
                Metrics::BODY,
                self.selection.clone(),
            )
            .with_math_enabled(self.enabled)
            .with_context_menu(self.menu.clone());
            context_menu(
                div()
                    .w(px(500.0))
                    .child(frame_reset(self.selection.clone()))
                    .children(markdown(&self.markdown, &ctx)),
                "math-message-menu",
                &self.menu,
                |_| {
                    vec![MenuItem::new("Copy Message", |_, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(
                            "whole message".to_owned(),
                        ));
                    })]
                },
            )
        }
    }

    #[gpui::test]
    fn disabling_math_skips_render_requests_and_toggles_existing_content(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut markdown = MarkdownView::new();
        markdown.set_text(r"Before $x^2$ after $$\frac{a}{b}$$ done", false);
        let menu = cx.update(ContextMenuHandle::new);
        let (view, cx) = cx.add_window_view(|_, _| MenuHarness {
            markdown,
            menu,
            selection: TranscriptSelection::default(),
            enabled: false,
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(
                view.selection
                    .registry
                    .borrow()
                    .entries()
                    .iter()
                    .all(|entry| !matches!(entry.geometry, TextGeometry::Math(_)))
            );
            for data in view
                .markdown
                .flats
                .borrow()
                .values()
                .filter_map(|flat| flat.math.as_ref())
            {
                assert!(
                    data.cache.borrow().keys.is_empty(),
                    "disabled math must not queue native work"
                );
            }
        });
        view.update(cx, |view, cx| {
            view.enabled = true;
            cx.notify();
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.selection
                    .registry
                    .borrow()
                    .entries()
                    .iter()
                    .filter(|entry| matches!(entry.geometry, TextGeometry::Math(_)))
                    .count(),
                2
            );
        });
        view.update(cx, |view, cx| {
            view.enabled = false;
            cx.notify();
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(
                view.selection
                    .registry
                    .borrow()
                    .entries()
                    .iter()
                    .all(|entry| !matches!(entry.geometry, TextGeometry::Math(_)))
            );
        });
    }

    #[gpui::test]
    fn formula_context_actions_copy_the_clicked_source_and_preserve_message_actions(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut markdown = MarkdownView::new();
        markdown.set_text(r"Before $x^2$ then $\frac{1}{2}$ after", false);
        let menu = cx.update(ContextMenuHandle::new);
        let (view, cx) = cx.add_window_view(|_, _| MenuHarness {
            markdown,
            menu: menu.clone(),
            selection: TranscriptSelection::default(),
            enabled: true,
        });
        cx.run_until_parked();
        let formula_point = view.read_with(cx, |view, _| {
            let registry = view.selection.registry.borrow();
            let TextGeometry::Math(geometry) = &registry.entries()[0].geometry else {
                panic!()
            };
            let frame = geometry.0.borrow();
            let (bounds, flow) = frame.as_ref().unwrap();
            let fragment = flow
                .fragments
                .iter()
                .find(|fragment| matches!(fragment.content, FragmentContent::Formula(1)))
                .unwrap();
            bounds.origin + fragment.origin + point(px(fragment.width / 2.0), px(2.0))
        });
        cx.simulate_mouse_down(formula_point, MouseButton::Right, gpui::Modifiers::none());
        assert!(menu.is_open());
        cx.update(|window, cx| window.focus(menu.focus_handle(), cx));
        cx.simulate_keystrokes("down enter");
        cx.update(|_, cx| {
            assert_eq!(
                cx.read_from_clipboard().unwrap().text().unwrap(),
                r"\frac{1}{2}"
            )
        });

        // The ordinary message action remains after the injected expression.
        cx.simulate_mouse_down(formula_point, MouseButton::Right, gpui::Modifiers::none());
        cx.update(|window, cx| window.focus(menu.focus_handle(), cx));
        cx.simulate_keystrokes("down down enter");
        cx.update(|_, cx| {
            assert_eq!(
                cx.read_from_clipboard().unwrap().text().unwrap(),
                "whole message"
            )
        });

        // The following prose click must not retain the previous formula item.
        cx.simulate_mouse_down(
            point(px(2.0), px(2.0)),
            MouseButton::Right,
            gpui::Modifiers::none(),
        );
        cx.update(|window, cx| window.focus(menu.focus_handle(), cx));
        cx.simulate_keystrokes("down enter");
        cx.update(|_, cx| {
            assert_eq!(
                cx.read_from_clipboard().unwrap().text().unwrap(),
                "whole message"
            )
        });

        // The opened action is a source snapshot even if the message changes.
        cx.simulate_mouse_down(formula_point, MouseButton::Right, gpui::Modifiers::none());
        view.update(cx, |view, cx| {
            view.markdown.set_text("New $z$", false);
            cx.notify();
        });
        cx.run_until_parked();
        cx.update(|window, cx| window.focus(menu.focus_handle(), cx));
        cx.simulate_keystrokes("down enter");
        cx.update(|_, cx| {
            assert_eq!(
                cx.read_from_clipboard().unwrap().text().unwrap(),
                r"\frac{1}{2}"
            )
        });
    }

    fn formula(range: Range<usize>, width: f32, ascent: f32, descent: f32) -> Segment {
        Segment {
            range,
            width,
            ascent,
            descent,
            content: SegmentContent::Formula(0),
            pill_margin_left: 0.0,
            pill_margin_right: 0.0,
            decor: InlineDecor::None,
            y_offset: 0.0,
        }
    }

    #[test]
    fn formulas_wrap_atomically_align_baselines_and_scale_to_narrow_widths() {
        let segs = vec![
            formula(0..3, 40.0, 10.0, 3.0),
            formula(3..9, 50.0, 25.0, 8.0),
        ];
        let flow = arrange(&segs, 100.0, 21.0, TextAlign::Left);
        assert_eq!(
            flow.fragments[0].origin.y + px(10.0),
            flow.fragments[1].origin.y + px(25.0)
        );
        let wrapped = arrange(&segs, 70.0, 21.0, TextAlign::Left);
        assert!(wrapped.fragments[1].row_top >= wrapped.fragments[0].row_height);
        let narrow = arrange(&segs[1..], 20.0, 21.0, TextAlign::Center);
        assert_eq!(narrow.size.width, px(20.0));
        assert_eq!(narrow.fragments[0].width, 20.0);
        assert_eq!(narrow.fragments[0].ascent, 10.0);
    }

    #[test]
    fn display_math_is_centered_inside_its_measured_bounds() {
        let flow = arrange(
            &[formula(0..5, 80.0, 20.0, 5.0)],
            400.0,
            21.0,
            TextAlign::Center,
        );
        assert_eq!(flow.fragments[0].origin.x, px(160.0));
        assert_eq!(flow.size.width, px(400.0));
        assert!(flow.fragments[0].origin.x + px(80.0) <= flow.size.width);
    }

    #[test]
    fn settled_math_reuses_placed_glyphs_and_geometry_without_retaining_images() {
        let mut cache = LayoutCache {
            segments: vec![formula(0..5, 80.0, 20.0, 5.0)],
            ..Default::default()
        };
        let first = cache.flow(400.0, 21.0, TextAlign::Left);
        for _ in 0..1000 {
            cache.flow(f32::INFINITY, 21.0, TextAlign::Left);
            assert!(Rc::ptr_eq(
                &first,
                &cache.flow(400.0, 21.0, TextAlign::Left)
            ));
        }
        assert!(!Rc::ptr_eq(
            &first,
            &cache.flow(100.0, 21.0, TextAlign::Left)
        ));
    }

    #[test]
    fn formula_selection_and_search_map_to_latex_source() {
        let flow = Rc::new(arrange(
            &[formula(4..18, 80.0, 20.0, 5.0)],
            100.0,
            21.0,
            TextAlign::Left,
        ));
        let geometry = Geometry::default();
        *geometry.0.borrow_mut() = Some((Bounds::new(point(px(10.0), px(20.0)), flow.size), flow));
        assert_eq!(
            geometry.index_for_position(point(px(11.0), px(25.0))),
            Ok(4)
        );
        assert_eq!(
            geometry.index_for_position(point(px(89.0), px(25.0))),
            Ok(18)
        );
        let rects = geometry.range_rects(&(7..10));
        assert_eq!(rects.len(), 1);
        assert_eq!(rects[0].left(), px(10.0));
        assert_eq!(rects[0].size.width, px(80.0));
    }

    #[gpui::test]
    fn mixed_text_preserves_styles_unicode_and_source_offsets(cx: &mut gpui::TestAppContext) {
        struct TestWindow;
        impl gpui::Render for TestWindow {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                div()
            }
        }
        let (_, cx) = cx.add_window_view(|_, _| TestWindow);
        cx.update(|window, _| {
            let source = "before **bold** $x^2$ 中文 👨‍👩‍👧‍👦 after";
            let tree = crate::md::parser::parse(source);
            let Block::Paragraph { runs } = &tree.blocks[0].block else {
                panic!()
            };
            let palette = Palette::from_theme(&Theme::dark());
            let flat = flatten(runs, &palette, FontWeight::NORMAL, palette.text);
            let data = flat.math.as_ref().unwrap();
            let metrics = [Some(math::Metrics {
                width: 30.0,
                ascent: 15.0,
                descent: 3.0,
            })];
            let segs = segments(&flat, &data.spans, &metrics, 14.0, 21.0, window);
            assert_eq!(segs.first().unwrap().range.start, 0);
            assert_eq!(segs.last().unwrap().range.end, flat.text.len());
            assert!(
                segs.windows(2)
                    .all(|pair| pair[0].range.end == pair[1].range.start)
            );
            let flow = arrange(&segs, 90.0, 21.0, TextAlign::Left);
            assert!(flow.size.height > px(21.0));
            assert!(flow.fragments.iter().all(|fragment| {
                flat.text.is_char_boundary(fragment.range.start)
                    && flat.text.is_char_boundary(fragment.range.end)
            }));
            assert_eq!(flow.fragments.first().unwrap().range.start, 0);
            assert_eq!(flow.fragments.last().unwrap().range.end, flat.text.len());
            assert!(
                flow.fragments
                    .windows(2)
                    .all(|pair| pair[0].range.end == pair[1].range.start)
            );
        });
    }

    #[gpui::test]
    fn background_math_completion_renders_and_then_reuses_the_same_layout(
        cx: &mut gpui::TestAppContext,
    ) {
        struct Harness {
            markdown: MarkdownView,
            selection: TranscriptSelection,
        }
        impl gpui::Render for Harness {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                let palette = Palette::from_theme(&Theme::dark());
                let ctx = Ctx::new("math-test", &palette, Metrics::BODY, self.selection.clone());
                div()
                    .w(px(400.0))
                    .child(frame_reset(self.selection.clone()))
                    .children(markdown(&self.markdown, &ctx))
            }
        }
        let mut markdown = MarkdownView::new();
        markdown.set_text(r"Before $x^2$ after $$\frac{a}{b}$$ done", false);
        let (view, cx) = cx.add_window_view(|_, _| Harness {
            markdown,
            selection: TranscriptSelection::default(),
        });
        cx.run_until_parked();
        let flows = view.read_with(cx, |view, _| {
            assert_eq!(view.selection.registry.borrow().entries().len(), 3);
            view.markdown
                .flats
                .borrow()
                .values()
                .filter_map(|flat| flat.math.as_ref())
                .map(|data| {
                    let cache = data.cache.borrow();
                    assert!(
                        cache.metrics.iter().all(Option::is_some),
                        "worker must complete native rendering"
                    );
                    cache.flow.as_ref().unwrap().2.clone()
                })
                .collect::<Vec<_>>()
        });
        assert_eq!(flows.len(), 2);
        view.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let current = view.markdown.flats.borrow();
            let current = current
                .values()
                .filter_map(|flat| flat.math.as_ref())
                .map(|data| data.cache.borrow().flow.as_ref().unwrap().2.clone())
                .collect::<Vec<_>>();
            assert!(
                flows
                    .iter()
                    .zip(current)
                    .all(|(previous, current)| Rc::ptr_eq(previous, &current))
            );
        });
    }

    #[gpui::test]
    fn inline_code_pills_use_scaled_font_real_padding_and_kinsoku_wrapping(
        cx: &mut gpui::TestAppContext,
    ) {
        struct TestWindow;
        impl gpui::Render for TestWindow {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                div()
            }
        }
        let (_, cx) = cx.add_window_view(|_, _| TestWindow);
        cx.update(|window, cx| {
            crate::assets::register_fonts(cx).expect("bundled fonts should register");
            let source = "请修改 `src/md/render.rs` 文件中的 `Metrics` 结构体，确保中文标点（如逗号、句号）不会掉到行首。";
            let tree = crate::md::parser::parse(source);
            let Block::Paragraph { runs } = &tree.blocks[0].block else {
                panic!("expected paragraph");
            };
            let palette = Palette::from_theme(&Theme::dark());
            let flat = flatten(runs, &palette, FontWeight::NORMAL, palette.text);
            assert!(flat.math.is_none());
            assert!(flat.prose_flow.is_some());
            assert_eq!(flat.code_ranges.len(), 2);

            let segs = segments(&flat, &[], &[], 14.0, 24.0, window);
            // 3 prose segments + 2 inline code segments = 5 total (NOT one per CJK char!).
            assert_eq!(segs.len(), 5);
            let code_segs: Vec<_> = segs
                .iter()
                .filter(|seg| seg.decor == InlineDecor::Code)
                .collect();
            assert_eq!(code_segs.len(), 2);
            for seg in &code_segs {
                let SegmentContent::Text { line, .. } = &seg.content else {
                    panic!("expected shaped code line");
                };
                assert_eq!(line.font_size, px(12.5));
                assert!(
                    seg.width >= f32::from(line.width()) + 2.0 * CODE_WASH_PAD_X,
                    "inline code span must reserve real horizontal padding: total={}, glyph={}",
                    seg.width,
                    f32::from(line.width())
                );
            }

            // Wrap tightly and verify no wrapped row starts with CJK closing punctuation.
            let flow = arrange(&segs, 180.0, 24.0, TextAlign::Left);
            assert!(flow.size.height > px(24.0));
            assert!(
                flow.code_pills.len() >= 2,
                "precomputed code pills must cover both inline code spans"
            );
            let mut prev_top = -1.0f32;
            for fragment in &flow.fragments {
                if (fragment.row_top - prev_top).abs() > 0.5 {
                    prev_top = fragment.row_top;
                    let first = flat.text[fragment.range.clone()].chars().next().unwrap();
                    assert!(
                        !is_closing_glue(first),
                        "wrapped row must not start with closing punctuation: {first:?}"
                    );
                }
            }
        });
    }

    #[gpui::test]
    fn cjk_paragraph_shapes_into_one_segment_and_one_fragment_per_visual_line(
        cx: &mut gpui::TestAppContext,
    ) {
        struct TestWindow;
        impl gpui::Render for TestWindow {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                div()
            }
        }
        let (_, cx) = cx.add_window_view(|_, _| TestWindow);
        cx.update(|window, _| {
            let source = "这是一段用于验证中文排版与滚动性能的长段落，包含全角括号（示例内容）、顿号、逗号和句号。我们希望整段文本只调用一次底层字体塑形接口，并按每一视觉行生成一个绘制片段，从而避免逐字创建绘制图层导致的滚动掉帧问题。";
            let tree = crate::md::parser::parse(source);
            let Block::Paragraph { runs } = &tree.blocks[0].block else {
                panic!("expected paragraph");
            };
            let palette = Palette::from_theme(&Theme::dark());
            let flat = flatten(runs, &palette, FontWeight::NORMAL, palette.text);
            let segs = segments(&flat, &[], &[], 14.0, 24.0, window);
            assert_eq!(
                segs.len(),
                1,
                "pure CJK paragraph must shape in a single CoreText segment"
            );

            let flow = arrange(&segs, 260.0, 24.0, TextAlign::Left);
            let visual_rows = (f32::from(flow.size.height) / 24.0).round() as usize;
            assert!(visual_rows >= 3, "paragraph should wrap to multiple rows");
            assert_eq!(
                flow.fragments.len(),
                visual_rows,
                "pure CJK paragraph must emit exactly one fragment per visual row, not one per character"
            );
            assert_eq!(flow.fragments.first().unwrap().range.start, 0);
            assert_eq!(flow.fragments.last().unwrap().range.end, flat.text.len());
            assert!(
                flow.fragments
                    .windows(2)
                    .all(|pair| pair[0].range.end == pair[1].range.start)
            );
        });
    }

    #[gpui::test]
    fn boundary_gluing_keeps_brackets_and_punctuation_attached_to_inline_code(
        cx: &mut gpui::TestAppContext,
    ) {
        struct TestWindow;
        impl gpui::Render for TestWindow {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                div()
            }
        }
        let (_, cx) = cx.add_window_view(|_, _| TestWindow);
        cx.update(|window, _| {
            let source = "请检查配置项（`Metrics`），确保在任意容器宽度下都不会出现孤立标点。";
            let tree = crate::md::parser::parse(source);
            let Block::Paragraph { runs } = &tree.blocks[0].block else {
                panic!("expected paragraph");
            };
            let palette = Palette::from_theme(&Theme::dark());
            let flat = flatten(runs, &palette, FontWeight::NORMAL, palette.text);
            let segs = segments(&flat, &[], &[], 14.0, 24.0, window);
            for width in (120..=340).step_by(7) {
                let flow = arrange(&segs, width as f32, 24.0, TextAlign::Left);
                let mut rows: Vec<String> = Vec::new();
                let mut prev_top = -1.0f32;
                for fragment in &flow.fragments {
                    if (fragment.row_top - prev_top).abs() > 0.5 {
                        prev_top = fragment.row_top;
                        rows.push(String::new());
                    }
                    rows.last_mut()
                        .unwrap()
                        .push_str(&flat.text[fragment.range.clone()]);
                }
                for (row_ix, row) in rows.iter().enumerate() {
                    if row_ix > 0 {
                        let first = row.chars().next().unwrap();
                        assert!(
                            !is_closing_glue(first),
                            "width={width} row {row_ix} started with closing punctuation: {rows:?}"
                        );
                    }
                    if row_ix + 1 < rows.len() {
                        let last = row.chars().next_back().unwrap();
                        assert!(
                            !is_opening_glue(last),
                            "width={width} row {row_ix} ended with opening bracket: {rows:?}"
                        );
                    }
                }
            }
        });
    }
}
