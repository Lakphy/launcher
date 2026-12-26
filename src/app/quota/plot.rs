//! GPUI canvas plotting, cached path geometry, keyboard/pointer sample
//! inspector, axis-pointer crosshair, and time ruler for the Quota history chart.
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    App, Bounds, Context, Div, FocusHandle, FontWeight, Hsla, IntoElement, KeyDownEvent,
    MouseMoveEvent, PathBuilder, PathStyle, Pixels, RenderOnce, StrokeOptions, TextRun, Window,
    canvas, div, fill, linear_color_stop, linear_gradient, point, prelude::*, px,
};

use crate::model::ProviderKind;
use crate::theme::{Theme, sp};
use crate::ui::tokens;

use super::model::{
    Observation, QuotaAxis, QuotaHistory, Reading, TimeTick, format_local_datetime,
};

const PLOT_INSET_TOP: f32 = 16.;
const PLOT_INSET_BOTTOM: f32 = 12.;
const PLOT_INSET_X: f32 = 10.;
const SPARSE_SYMBOL_THRESHOLD: usize = 20;
const RDP_SIMPLIFY_EPSILON_PX: f32 = 2.2;

// Refined ECharts-inspired palette balanced for both dark and light surfaces.
// Dashes always indicate missing observations, regardless of the series.
pub(super) fn series_color(index: usize, theme: Theme) -> Hsla {
    let colors = if theme.is_dark {
        [0x5B8FF9, 0x34D399, 0xF5A623, 0xA78BFA, 0xFB7185, 0x38BDF8]
    } else {
        [0x3B6EF6, 0x0D9488, 0xD97706, 0x7C3AED, 0xE11D48, 0x0284C7]
    };
    gpui::rgb(colors[index % colors.len()]).into()
}

/// Modern ECharts-style legend swatch: a smooth colored stroke with a crisp
/// hollow ringed symbol whose subtle silhouette also distinguishes series
/// without relying on color alone.
pub(super) fn series_key(style: usize, ink: Hsla, surface: Hsla) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, win, _| {
            let mid = bounds.center();
            win.paint_quad(
                fill(
                    Bounds::new(
                        point(bounds.left(), mid.y - px(1.)),
                        gpui::size(bounds.size.width, px(2.)),
                    ),
                    ink,
                )
                .corner_radii(px(1.)),
            );
            paint_ring_marker(win, mid, ink, surface, style, 3.6);
        },
    )
    .w(px(18.))
    .h(px(10.))
    .flex_none()
}

fn series_dot(style: usize, ink: Hsla, surface: Hsla) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, win, _| {
            paint_ring_marker(win, bounds.center(), ink, surface, style, 3.6);
        },
    )
    .size(px(10.))
    .flex_none()
}

fn paint_ring_marker(
    win: &mut Window,
    p: gpui::Point<Pixels>,
    ink: Hsla,
    core: Hsla,
    style: usize,
    radius: f32,
) {
    let r = px(radius);
    let inner = px((radius * 0.48).max(1.4));
    match style % 4 {
        0 => {
            win.paint_quad(
                fill(
                    Bounds::new(point(p.x - r, p.y - r), gpui::size(r * 2., r * 2.)),
                    ink,
                )
                .corner_radii(r),
            );
            win.paint_quad(
                fill(
                    Bounds::new(
                        point(p.x - inner, p.y - inner),
                        gpui::size(inner * 2., inner * 2.),
                    ),
                    core,
                )
                .corner_radii(inner),
            );
        }
        1 => {
            let corner = px((radius * 0.42).max(1.2));
            let inner_corner = px((radius * 0.22).max(0.8));
            win.paint_quad(
                fill(
                    Bounds::new(point(p.x - r, p.y - r), gpui::size(r * 2., r * 2.)),
                    ink,
                )
                .corner_radii(corner),
            );
            win.paint_quad(
                fill(
                    Bounds::new(
                        point(p.x - inner, p.y - inner),
                        gpui::size(inner * 2., inner * 2.),
                    ),
                    core,
                )
                .corner_radii(inner_corner),
            );
        }
        2 => {
            let diamond = |rad: Pixels| {
                let mut path = PathBuilder::fill();
                path.move_to(point(p.x, p.y - rad));
                path.line_to(point(p.x + rad, p.y));
                path.line_to(point(p.x, p.y + rad));
                path.line_to(point(p.x - rad, p.y));
                path.close();
                path.build().ok()
            };
            if let Some(outer) = diamond(r * 1.1) {
                win.paint_path(outer, ink);
            }
            if let Some(hole) = diamond(inner * 1.05) {
                win.paint_path(hole, core);
            }
        }
        _ => {
            // Solid pill-circle with an outer ring silhouette so it stays clean
            // and modern while differing from the hollow circle of series 0.
            win.paint_quad(
                fill(
                    Bounds::new(point(p.x - r, p.y - r), gpui::size(r * 2., r * 2.)),
                    ink,
                )
                .corner_radii(r),
            );
            let tiny = px((radius * 0.30).max(1.0));
            win.paint_quad(
                fill(
                    Bounds::new(
                        point(p.x - tiny, p.y - tiny),
                        gpui::size(tiny * 2., tiny * 2.),
                    ),
                    core,
                )
                .corner_radii(tiny),
            );
        }
    }
}

fn is_series_visible(visible_mask: u64, index: usize) -> bool {
    if index >= 64 {
        true
    } else {
        (visible_mask & (1u64 << index)) != 0
    }
}

fn stroke_builder(width: f32) -> PathBuilder {
    PathBuilder::default().with_style(PathStyle::Stroke(StrokeOptions {
        line_width: width,
        miter_limit: 1.5,
        ..StrokeOptions::default()
    }))
}

#[derive(Clone, Copy, PartialEq)]
struct PlotScale {
    start: i64,
    end: i64,
    left: Pixels,
    top: Pixels,
    width: f32,
    height: f32,
}

impl PlotScale {
    fn new(bounds: Bounds<Pixels>, start: i64, end: i64) -> Self {
        Self {
            start,
            end,
            left: bounds.origin.x + px(PLOT_INSET_X),
            top: bounds.origin.y + px(PLOT_INSET_TOP),
            width: (f32::from(bounds.size.width) - 2. * PLOT_INSET_X).max(0.),
            height: (f32::from(bounds.size.height) - PLOT_INSET_TOP - PLOT_INSET_BOTTOM).max(0.),
        }
    }

    fn bottom(&self) -> Pixels {
        self.top + px(self.height)
    }

    fn x(&self, at: i64) -> Pixels {
        let span = (self.end - self.start).max(1) as f64;
        self.left + px(((at - self.start) as f64 / span) as f32 * self.width)
    }

    fn position(&self, at: i64, fraction: f64) -> gpui::Point<Pixels> {
        point(
            self.x(at),
            self.top + px((1. - fraction) as f32 * self.height),
        )
    }

    fn y_fraction(&self, y: Pixels) -> f32 {
        if self.height <= 0. {
            0.5
        } else {
            (f32::from(y - self.top) / self.height).clamp(0.0, 1.0)
        }
    }

    /// ECharts `trigger: 'axis'` horizontal snapping: hovering anywhere vertically
    /// inside a continuous run snaps to the nearest measured timestamp, while
    /// wide missing-data gaps clear the crosshair cleanly.
    fn hit_test(
        &self,
        history: &QuotaHistory,
        visible_mask: u64,
        pointer: gpui::Point<Pixels>,
    ) -> Option<i64> {
        const SNAP_PX: f32 = 16.;
        if self.width <= 0. || self.height <= 0. {
            return None;
        }
        if pointer.y < self.top - px(12.)
            || pointer.y > self.bottom() + px(12.)
            || pointer.x < self.left - px(SNAP_PX)
            || pointer.x > self.left + px(self.width) + px(SNAP_PX)
        {
            return None;
        }
        let samples = &history.observations;
        if samples.is_empty() {
            return None;
        }
        let has_visible = |obs: &Observation| {
            obs.values
                .iter()
                .any(|&(idx, _)| is_series_visible(visible_mask, idx))
        };
        let split = samples.partition_point(|s| self.x(s.at) < pointer.x);
        let left = samples[..split].iter().rev().find(|s| has_visible(s));
        let right = samples[split..].iter().find(|s| has_visible(s));
        match (left, right) {
            (Some(l), Some(r)) => {
                let dl = f32::from((pointer.x - self.x(l.at)).abs());
                let dr = f32::from((self.x(r.at) - pointer.x).abs());
                let (nearest, dist) = if dl <= dr { (l.at, dl) } else { (r.at, dr) };
                let contiguous = r.at - l.at <= history.gap_threshold_secs;
                if contiguous || dist <= SNAP_PX {
                    Some(nearest)
                } else {
                    None
                }
            }
            (Some(obs), None) | (None, Some(obs)) => {
                let dist = f32::from((pointer.x - self.x(obs.at)).abs());
                (dist <= SNAP_PX).then_some(obs.at)
            }
            (None, None) => None,
        }
    }
}

struct SampleInspector {
    at: Option<i64>,
    pointer_y: Option<f32>,
    focus: FocusHandle,
}

impl SampleInspector {
    fn select(&mut self, at: Option<i64>, pointer_y: Option<f32>, cx: &mut Context<Self>) {
        let y_moved = match (self.pointer_y, pointer_y) {
            (Some(a), Some(b)) => at.is_some() && (a - b).abs() > 0.04,
            (None, None) => false,
            _ => at.is_some(),
        };
        if self.at != at || y_moved {
            self.at = at;
            self.pointer_y = if at.is_some() { pointer_y } else { None };
            cx.notify();
        }
    }
}

#[derive(IntoElement)]
pub(super) struct QuotaPlot {
    pub(super) history: Arc<QuotaHistory>,
    pub(super) ticks: Arc<[TimeTick]>,
    pub(super) provider: ProviderKind,
    pub(super) start: i64,
    pub(super) end: i64,
    pub(super) height: f32,
    pub(super) theme: Theme,
    pub(super) visible_mask: u64,
    pub(super) focused_series: Option<usize>,
}

impl RenderOnce for QuotaPlot {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            history,
            ticks,
            provider,
            start,
            end,
            height,
            theme,
            visible_mask,
            focused_series,
        } = self;
        let inspector =
            window.use_keyed_state(("quota-inspector", provider as usize), cx, |window, cx| {
                // A tracked div takes tab eligibility from the handle.
                let focus = cx.focus_handle().tab_stop(true);
                cx.on_blur(&focus, window, |this: &mut SampleInspector, _, cx| {
                    this.select(None, None, cx)
                })
                .detach();
                SampleInspector {
                    at: None,
                    pointer_y: None,
                    focus,
                }
            });
        let inspector_state = inspector.read(cx);
        let selected = inspector_state.at.and_then(|at| {
            history
                .observations
                .binary_search_by_key(&at, |s| s.at)
                .ok()
                .filter(|&i| {
                    history.observations[i]
                        .values
                        .iter()
                        .any(|&(idx, _)| is_series_visible(visible_mask, idx))
                })
        });
        let pointer_y = inspector_state.pointer_y;
        let data = Arc::clone(&history);
        let geometry = Rc::new(Cell::new(None));
        let plot_geometry = Rc::clone(&geometry);
        let cache = window.use_keyed_state(("quota-plot-paths", provider as usize), cx, |_, _| {
            None::<PlotPaths>
        });
        let plot = canvas(
            move |bounds, _, _| {
                let scale = PlotScale::new(bounds, start, end);
                plot_geometry.set(Some(scale));
                scale
            },
            move |_, scale, win, cx| {
                cache.update(cx, |paths, _| {
                    let rebuild = paths.as_ref().is_none_or(|p| {
                        p.scale != scale
                            || p.visible_mask != visible_mask
                            || p.history.as_ptr() != Arc::as_ptr(&data)
                    });
                    if rebuild {
                        *paths = Some(PlotPaths::new(&data, scale, visible_mask));
                    }
                    paths.as_ref().unwrap().paint(
                        &data,
                        selected,
                        pointer_y,
                        focused_series,
                        visible_mask,
                        theme,
                        win,
                    );
                });
            },
        )
        .size_full();
        let mouse = inspector.clone();
        let leave = inspector.clone();
        let dismiss = inspector.clone();
        let mouse_data = Arc::clone(&history);
        let key_data = Arc::clone(&history);
        let plot = div()
            .id("quota-sample-plot")
            .role(gpui::Role::Group)
            .aria_label(tr!("quota.legend"))
            .debug_selector(|| "quota-sample-plot".into())
            .relative()
            .w_full()
            .h(px(height))
            .rounded(tokens::radius::sm())
            .border_1()
            .border_color(gpui::transparent_black())
            .track_focus(&inspector.read(cx).focus)
            .focus_visible(|s| s.border_color(theme.accent))
            .on_mouse_move(move |event: &MouseMoveEvent, _, cx| {
                let hit = geometry.get().and_then(|scale| {
                    scale
                        .hit_test(&mouse_data, visible_mask, event.position)
                        .map(|at| (at, scale.y_fraction(event.position.y)))
                });
                let (at, py) = match hit {
                    Some((at, py)) => (Some(at), Some(py)),
                    None => (None, None),
                };
                mouse.update(cx, |s, cx| s.select(at, py, cx));
            })
            // Keyboard navigation replaces the pointer sample. GPUI's
            // default synthetic mouse-out on a key press would erase it.
            .hover_listener_mode(gpui::HoverListenerMode::InputModalityIndependent)
            .on_hover(move |inside, _, cx| {
                if !inside {
                    leave.update(cx, |s, cx| s.select(None, None, cx));
                }
            })
            .on_action(move |_: &crate::CancelTurn, _, cx| {
                if selected.is_some() {
                    dismiss.update(cx, |s, cx| s.select(None, None, cx));
                } else {
                    cx.propagate();
                }
            })
            .on_key_down(move |event: &KeyDownEvent, _, cx| {
                if event.keystroke.modifiers.modified() {
                    return;
                }
                let observations = &key_data.observations;
                let visible = |&i: &usize| {
                    observations[i]
                        .values
                        .iter()
                        .any(|&(idx, _)| is_series_visible(visible_mask, idx))
                };
                let count = observations.len();
                let next = match event.keystroke.key.as_str() {
                    "left" => (0..selected.unwrap_or(count)).rfind(visible).or(selected),
                    "right" => (selected.map_or(0, |i| i + 1)..count)
                        .find(visible)
                        .or(selected),
                    "home" => (0..count).find(visible),
                    "end" => (0..count).rfind(visible),
                    _ => return,
                };
                let Some(next) = next else { return };
                inspector.update(cx, |s, cx| {
                    s.select(Some(observations[next].at), None, cx);
                });
                cx.stop_propagation();
            })
            .child(plot)
            .when_some(selected, |el, index| {
                let sample = &history.observations[index];
                let span = (end - start).max(1) as f64;
                let fraction = ((sample.at - start) as f64 / span).clamp(0.0, 1.0) as f32;
                el.child(sample_readout(
                    sample,
                    &history,
                    visible_mask,
                    focused_series,
                    fraction,
                    pointer_y,
                    height,
                    end - start,
                    theme,
                ))
            });

        let selected_at = selected.map(|i| history.observations[i].at);
        let guided_y: Option<(usize, f64)> = selected.and_then(|sample_idx| {
            let sample = &history.observations[sample_idx];
            let visible: Vec<(usize, f64)> = sample
                .values
                .iter()
                .copied()
                .filter(|&(idx, _)| is_series_visible(visible_mask, idx))
                .collect();
            let chosen = if let Some(focus_idx) = focused_series {
                visible
                    .iter()
                    .copied()
                    .find(|&(idx, _)| idx == focus_idx)
                    .or_else(|| visible.first().copied())
            } else if let Some(py) = pointer_y {
                visible
                    .iter()
                    .copied()
                    .min_by(|&(idx_a, val_a), &(idx_b, val_b)| {
                        let ya = 1.0
                            - history.axes[history.series[idx_a].axis].height_fraction(val_a)
                                as f32;
                        let yb = 1.0
                            - history.axes[history.series[idx_b].axis].height_fraction(val_b)
                                as f32;
                        (ya - py).abs().total_cmp(&(yb - py).abs())
                    })
            } else {
                visible.first().copied()
            };
            chosen.map(|(series_idx, val)| (history.series[series_idx].axis, val))
        });

        let ruler = |axis_idx: usize, axis: &QuotaAxis, is_right: bool| {
            let active = guided_y
                .filter(|&(idx, _)| idx == axis_idx)
                .map(|(_, val)| val);
            render_y_axis(axis, height, is_right, active, theme)
        };
        div()
            .w_full()
            .flex()
            .items_start()
            .gap(px(8.))
            .child(ruler(0, &history.axes[0], false))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .child(plot)
                    .child(time_ruler(ticks, start, end, selected_at, theme)),
            )
            .children(
                history
                    .axes
                    .iter()
                    .enumerate()
                    .skip(1)
                    .map(|(axis_idx, axis)| ruler(axis_idx, axis, true)),
            )
    }
}

fn render_y_axis(
    axis: &QuotaAxis,
    height: f32,
    is_right: bool,
    active_value: Option<f64>,
    theme: Theme,
) -> Div {
    let plot_h = (height - PLOT_INSET_TOP - PLOT_INSET_BOTTOM).max(1.);
    let min_width = if axis.currency.is_some() { 48. } else { 38. };
    let mut col = div()
        .relative()
        .h(px(height))
        .min_w(px(min_width))
        .flex_none()
        .text_size(tokens::font::caption())
        .line_height(tokens::font::caption_line())
        .text_color(theme.text_tertiary);

    if let Some(unit) = &axis.currency {
        col = col.child(
            div()
                .absolute()
                .top(px(0.))
                .when(!is_right, |el| el.right(px(0.)))
                .when(is_right, |el| el.left(px(0.)))
                .text_size(sp(10.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text_tertiary)
                .child(unit.clone()),
        );
    }

    for &tick in &axis.ticks {
        let frac = axis.height_fraction(tick) as f32;
        let y = PLOT_INSET_TOP + (1. - frac) * plot_h;
        col = col.child(
            div()
                .absolute()
                .top(px((y - 7.).clamp(0., height - 14.)))
                .when(!is_right, |el| el.right(px(0.)).text_right())
                .when(is_right, |el| el.left(px(0.)).text_left())
                .h(px(14.))
                .flex()
                .items_center()
                .child(axis.format_tick(tick)),
        );
    }

    if let Some(value) = active_value {
        let frac = axis.height_fraction(value) as f32;
        let y = PLOT_INSET_TOP + (1. - frac) * plot_h;
        let label = if axis.currency.is_none() {
            format!("{value:.0}%")
        } else {
            let raw = format!("{value:.2}");
            raw.trim_end_matches('0').trim_end_matches('.').to_owned()
        };
        col = col.child(
            div()
                .absolute()
                .top(px((y - 9.).clamp(0., height - 18.)))
                .when(!is_right, |el| el.right(px(0.)))
                .when(is_right, |el| el.left(px(0.)))
                .px(px(5.))
                .py(px(1.))
                .rounded(tokens::radius::xs())
                .bg(theme.inverse)
                .text_color(theme.on_inverse)
                .text_size(sp(10.5))
                .line_height(sp(14.))
                .font_weight(FontWeight::MEDIUM)
                .child(label),
        );
    }
    col
}

// Calendar/clock-aligned time ruler with downward ECharts axis ticks,
// emphasized day boundaries, and a pixel-centered inverted axis-pointer badge.
fn time_ruler(
    ticks: Arc<[TimeTick]>,
    start: i64,
    end: i64,
    selected_at: Option<i64>,
    theme: Theme,
) -> impl IntoElement {
    let span = (end - start).max(1);
    let badge_fmt = if span <= 600 {
        "%H:%M:%S"
    } else if span <= 86_400 {
        "%H:%M"
    } else {
        "%m-%d %H:%M"
    };

    canvas(
        |_, _, _| (),
        move |bounds, _, win, cx| {
            let base_font = win.text_style().font();
            let bold_font = {
                let mut f = base_font.clone();
                f.weight = FontWeight::MEDIUM;
                f
            };
            let size = sp(11.).to_pixels(win.rem_size());
            let left = bounds.left() + px(PLOT_INSET_X);
            let width = (bounds.size.width - px(2. * PLOT_INSET_X)).max(px(0.));
            if width <= px(0.) {
                return;
            }

            // Pre-shape tick lines before painting so `win` is not borrowed twice.
            let shaped: Vec<_> = ticks
                .iter()
                .filter_map(|tick| {
                    let frac = ((tick.at - start) as f64 / span as f64) as f32;
                    if !(0.0..=1.0).contains(&frac) {
                        return None;
                    }
                    let run = TextRun {
                        len: tick.label.len(),
                        font: if tick.emphasized {
                            bold_font.clone()
                        } else {
                            base_font.clone()
                        },
                        color: if tick.emphasized {
                            theme.text_secondary
                        } else {
                            theme.text_tertiary
                        },
                        ..Default::default()
                    };
                    let line = win
                        .text_system()
                        .shape_line(tick.label.clone(), size, &[run], None);
                    Some((frac, line))
                })
                .collect();

            let clearance = size * 1.1;
            let mut occupied = -clearance;
            for (frac, line) in shaped {
                if line.width > width {
                    continue;
                }
                let tick_x = width * frac;
                let offset = (tick_x - line.width * 0.5).clamp(px(0.), width - line.width);
                if offset < occupied + clearance {
                    continue;
                }
                occupied = offset + line.width;

                // Crisp 4px downward axis tick aligned to the exact timestamp.
                win.paint_quad(fill(
                    Bounds::new(
                        point(left + tick_x, bounds.top()),
                        gpui::size(px(1.), px(4.)),
                    ),
                    theme.border_strong,
                ));
                let _ = line.paint(
                    point(left + offset, bounds.top() + px(5.)),
                    bounds.size.height - px(5.),
                    gpui::TextAlign::Left,
                    None,
                    win,
                    cx,
                );
            }

            // Pixel-exact inverted ECharts axisPointer timestamp pill.
            if let Some(at) = selected_at {
                let label: gpui::SharedString = format_local_datetime(at, badge_fmt).into();
                if !label.is_empty() {
                    let badge_size = sp(10.5).to_pixels(win.rem_size());
                    let run = TextRun {
                        len: label.len(),
                        font: bold_font,
                        color: theme.on_inverse,
                        ..Default::default()
                    };
                    let badge_line = win
                        .text_system()
                        .shape_line(label, badge_size, &[run], None);
                    let pad_x = px(6.);
                    let pill_w = badge_line.width + pad_x * 2.;
                    let pill_h = sp(16.).to_pixels(win.rem_size());
                    let frac = ((at - start) as f64 / span as f64).clamp(0.0, 1.0) as f32;
                    let center_x = left + width * frac;
                    let pill_x =
                        (center_x - pill_w * 0.5).clamp(bounds.left(), bounds.right() - pill_w);
                    let pill_y = bounds.top() + px(3.);
                    win.paint_quad(
                        fill(
                            Bounds::new(point(pill_x, pill_y), gpui::size(pill_w, pill_h)),
                            theme.inverse,
                        )
                        .corner_radii(tokens::radius::xs()),
                    );
                    let _ = badge_line.paint(
                        point(pill_x + pad_x, pill_y + px(1.)),
                        pill_h,
                        gpui::TextAlign::Left,
                        None,
                        win,
                        cx,
                    );
                }
            }
        },
    )
    .w_full()
    .h(sp(22.))
}

struct SeriesPaths {
    series_index: usize,
    style: usize,
    is_flat_ceiling: bool,
    wash: Option<gpui::Path>,
    glow: Option<gpui::Path>,
    line: Option<gpui::Path>,
    gaps: Option<gpui::Path>,
    sparse_dots: Vec<gpui::Point<Pixels>>,
    terminal_dot: Option<gpui::Point<Pixels>>,
    /// Horizontal extent of each solid run the line and wash cover.
    #[cfg(test)]
    run_spans: Vec<(Pixels, Pixels)>,
}

struct PlotPaths {
    scale: PlotScale,
    visible_mask: u64,
    history: std::sync::Weak<QuotaHistory>,
    grid_dashes: Option<gpui::Path>,
    series: Vec<SeriesPaths>,
}

/// Ramer–Douglas–Peucker polyline simplification in screen pixels. Strips
/// quantized 1% integer micro-staircases while faithfully preserving every
/// real trend change, extremum, and run endpoint.
fn simplify_rdp(points: &[(f32, f32)], epsilon: f32) -> Vec<(f32, f32)> {
    if points.len() <= 2 {
        return points.to_vec();
    }
    let mut keep = vec![false; points.len()];
    keep[0] = true;
    keep[points.len() - 1] = true;
    let mut stack = vec![(0usize, points.len() - 1)];
    while let Some((start, end)) = stack.pop() {
        if end <= start + 1 {
            continue;
        }
        let (ax, ay) = points[start];
        let (bx, by) = points[end];
        let dx = bx - ax;
        let dy = by - ay;
        let len_sq = dx * dx + dy * dy;
        let mut best_idx = None;
        let mut best_dist = 0.0_f32;
        for (idx, &(px_val, py_val)) in points.iter().enumerate().take(end).skip(start + 1) {
            let dist = if len_sq <= 1e-6 {
                ((px_val - ax).powi(2) + (py_val - ay).powi(2)).sqrt()
            } else {
                ((dy * px_val - dx * py_val + bx * ay - by * ax).abs()) / len_sq.sqrt()
            };
            if dist > best_dist {
                best_dist = dist;
                best_idx = Some(idx);
            }
        }
        if best_dist > epsilon
            && let Some(mid) = best_idx
        {
            keep[mid] = true;
            stack.push((start, mid));
            stack.push((mid, end));
        }
    }
    points
        .iter()
        .enumerate()
        .filter_map(|(i, &p)| keep[i].then_some(p))
        .collect()
}

/// Softens hard 90-degree elbows where a steep quota jump (such as a reset)
/// meets a flat plateau by widening the horizontal transition span symmetrically
/// while staying strictly within the neighboring flat segments and run bounds.
fn soften_steep_elbows(knots: &mut [(f32, f32)]) {
    let n = knots.len();
    if n < 3 {
        return;
    }
    let orig: Vec<(f32, f32)> = knots.to_vec();
    let mut shifts = vec![0.0_f32; n];
    for i in 0..n - 1 {
        let dx = orig[i + 1].0 - orig[i].0;
        let dy = (orig[i + 1].1 - orig[i].1).abs();
        let target_dx = (dy * 0.55).clamp(14.0, 32.0);
        if dy < 5.0 || dx >= target_dx {
            continue;
        }
        let need = (target_dx - dx) * 0.5;
        let step_dy = orig[i + 1].1 - orig[i].1;
        if i > 0 {
            let prev_dx = orig[i].0 - orig[i - 1].0;
            let prev_dy = orig[i].1 - orig[i - 1].1;
            if prev_dx > 8.0 && (prev_dy.abs() < dy * 0.35 || prev_dy * step_dy <= 0.0) {
                let s = need.min(prev_dx * 0.38).min(16.0);
                shifts[i] = shifts[i].min(-s);
            }
        }
        if i + 2 < n {
            let next_dx = orig[i + 2].0 - orig[i + 1].0;
            let next_dy = orig[i + 2].1 - orig[i + 1].1;
            if next_dx > 8.0 && (next_dy.abs() < dy * 0.35 || next_dy * step_dy <= 0.0) {
                let s = need.min(next_dx * 0.38).min(16.0);
                shifts[i + 1] = shifts[i + 1].max(s);
            }
        }
    }
    for i in 1..n - 1 {
        let min_x = knots[i - 1].0 + 1.0;
        let next_floor = orig[i + 1].0 + shifts[i + 1].min(0.0);
        let max_x = next_floor - 1.0;
        if min_x < max_x {
            knots[i].0 = (orig[i].0 + shifts[i]).clamp(min_x, max_x);
        }
    }
}

/// Screen-space Brodlie-weighted Fritsch–Carlson monotone cubic tangents (dy/dx).
fn screen_monotone_tangents(points: &[(f32, f32)]) -> Vec<f32> {
    let n = points.len();
    if n < 2 {
        return vec![0.0; n];
    }
    let mut dx = Vec::with_capacity(n - 1);
    let mut slopes = Vec::with_capacity(n - 1);
    for i in 0..n - 1 {
        let h = points[i + 1].0 - points[i].0;
        let d = points[i + 1].1 - points[i].1;
        dx.push(h);
        slopes.push(if h <= 1e-4 { 0.0 } else { d / h });
    }
    let mut tangents = vec![0.0; n];
    if n == 2 {
        // Gentle horizontal S-curve easing for isolated 2-point drops/rises.
        return tangents;
    }
    for i in 1..n - 1 {
        let m0 = slopes[i - 1];
        let m1 = slopes[i];
        if m0 * m1 <= 0.0 {
            tangents[i] = 0.0;
        } else {
            let h0 = dx[i - 1];
            let h1 = dx[i];
            let w1 = 2.0 * h1 + h0;
            let w2 = h1 + 2.0 * h0;
            tangents[i] = (w1 + w2) / (w1 / m0 + w2 / m1);
        }
    }
    let endpoint = |h0: f32, h1: f32, m0: f32, m1: f32| -> f32 {
        if m0 == 0.0 || h0 + h1 <= 1e-4 {
            return 0.0;
        }
        let mut d = ((2.0 * h0 + h1) * m0 - h0 * m1) / (h0 + h1);
        if d.signum() != m0.signum() {
            d = 0.0;
        } else if m0.signum() != m1.signum() && d.abs() > 3.0 * m0.abs() {
            d = 3.0 * m0;
        }
        d
    };
    tangents[0] = endpoint(dx[0], dx[1], slopes[0], slopes[1]);
    tangents[n - 1] = endpoint(dx[n - 2], dx[n - 3], slopes[n - 2], slopes[n - 3]);
    for i in 0..n - 1 {
        let m = slopes[i];
        if m == 0.0 {
            tangents[i] = 0.0;
            tangents[i + 1] = 0.0;
            continue;
        }
        let a = tangents[i] / m;
        let b = tangents[i + 1] / m;
        let mag_sq = a * a + b * b;
        if mag_sq > 9.0 {
            let tau = 3.0 / mag_sq.sqrt();
            tangents[i] = tau * a * m;
            tangents[i + 1] = tau * b * m;
        }
    }
    tangents
}

fn emit_smooth_run(
    path: &mut PathBuilder,
    knots: &[(f32, f32)],
    tangents: &[f32],
    top: f32,
    bottom: f32,
) {
    for i in 0..knots.len() - 1 {
        let (x0, y0) = knots[i];
        let (x1, y1) = knots[i + 1];
        let to = point(px(x1), px(y1));
        if (y1 - y0).abs() < 0.25 {
            path.line_to(to);
            continue;
        }
        let dx = x1 - x0;
        let step_x = dx / 3.0;
        let min_y = y0.min(y1).max(top);
        let max_y = y0.max(y1).min(bottom);
        let c1_y = (y0 + tangents[i] * step_x).clamp(min_y, max_y);
        let c2_y = (y1 - tangents[i + 1] * step_x).clamp(min_y, max_y);
        path.cubic_bezier_to(
            to,
            point(px(x0 + step_x), px(c1_y)),
            point(px(x1 - step_x), px(c2_y)),
        );
    }
}

impl PlotPaths {
    fn new(data: &Arc<QuotaHistory>, scale: PlotScale, visible_mask: u64) -> Self {
        let mut paths = Self {
            scale,
            visible_mask,
            history: Arc::downgrade(data),
            grid_dashes: None,
            series: Vec::new(),
        };
        if scale.width <= 0. || scale.height <= 0. {
            return paths;
        }

        // Batch all interior horizontal dashed gridlines into one cached path.
        if let Some(primary_axis) = data.axes.first()
            && primary_axis.ticks.len() > 1
        {
            let mut grid = stroke_builder(1.0).dash_array(&[px(4.), px(4.)]);
            let right = scale.left + px(scale.width);
            for &tick in primary_axis.ticks.iter().skip(1) {
                let frac = primary_axis.height_fraction(tick);
                let y = scale.top + px((1. - frac) as f32 * scale.height);
                grid.move_to(point(scale.left, y));
                grid.line_to(point(right, y));
            }
            paths.grid_dashes = grid.build().ok();
        }

        let top_f = f32::from(scale.top);
        let bottom = scale.bottom();
        let bottom_f = f32::from(bottom);
        for (series_index, series) in data.series.iter().enumerate() {
            if !is_series_visible(visible_mask, series_index) {
                continue;
            }
            let axis = &data.axes[series.axis];
            let pos = |p: &Reading| scale.position(p.at, axis.height_fraction(p.value));
            let style = series.style_index;
            let show_sparse_dots = series.raw_point_count <= SPARSE_SYMBOL_THRESHOLD;
            let is_flat_ceiling = series.currency.is_none()
                && series.observed_bounds.0 >= 99.5
                && series.observed_bounds.1 >= 99.5;

            let mut line = stroke_builder(2.25);
            let mut glow = stroke_builder(6.0);
            let mut wash = PathBuilder::fill();
            let mut gaps = stroke_builder(1.25).dash_array(&[px(3.), px(4.)]);
            let mut has_gaps = false;
            let mut has_runs = false;
            #[cfg(test)]
            let mut run_spans = Vec::new();
            let mut sparse_dots = Vec::new();
            let mut previous_end = None;

            for run in series.points.chunk_by(|_, next| !next.gap) {
                let first = pos(&run[0]);
                let last = pos(run.last().unwrap());
                if let Some(before) = previous_end {
                    gaps.move_to(before);
                    gaps.line_to(first);
                    has_gaps = true;
                }
                previous_end = Some(last);

                if run.len() == 1 {
                    sparse_dots.push(first);
                    continue;
                }
                if show_sparse_dots {
                    for reading in run {
                        sparse_dots.push(pos(reading));
                    }
                }

                let raw_pts: Vec<(f32, f32)> = run
                    .iter()
                    .map(|r| {
                        let p = pos(r);
                        (f32::from(p.x), f32::from(p.y))
                    })
                    .collect();
                let mut knots = simplify_rdp(&raw_pts, RDP_SIMPLIFY_EPSILON_PX);
                soften_steep_elbows(&mut knots);
                let tangents = screen_monotone_tangents(&knots);

                has_runs = true;
                #[cfg(test)]
                run_spans.push((first.x, last.x));
                line.move_to(first);
                glow.move_to(first);
                wash.move_to(first);
                emit_smooth_run(&mut line, &knots, &tangents, top_f, bottom_f);
                emit_smooth_run(&mut glow, &knots, &tangents, top_f, bottom_f);
                emit_smooth_run(&mut wash, &knots, &tangents, top_f, bottom_f);

                wash.line_to(point(last.x, bottom));
                wash.line_to(point(first.x, bottom));
                wash.close();
            }

            let terminal_dot = series.points.last().map(pos);
            paths.series.push(SeriesPaths {
                series_index,
                style,
                is_flat_ceiling,
                wash: has_runs.then(|| wash.build().ok()).flatten(),
                glow: has_runs.then(|| glow.build().ok()).flatten(),
                line: has_runs.then(|| line.build().ok()).flatten(),
                gaps: has_gaps.then(|| gaps.build().ok()).flatten(),
                sparse_dots,
                terminal_dot,
                #[cfg(test)]
                run_spans,
            });
        }
        paths
    }

    #[allow(clippy::too_many_arguments)]
    fn paint(
        &self,
        data: &QuotaHistory,
        selected: Option<usize>,
        pointer_y: Option<f32>,
        focused_series: Option<usize>,
        visible_mask: u64,
        theme: Theme,
        win: &mut Window,
    ) {
        let scale = self.scale;
        let bottom = scale.bottom();

        // 1. Crisp, delicate dashed horizontal split lines.
        if let Some(grid) = &self.grid_dashes {
            let grid_ink = if theme.is_dark {
                gpui::hsla(0., 0., 1., 0.09)
            } else {
                gpui::hsla(0., 0., 0., 0.11)
            };
            win.paint_path(grid.clone(), grid_ink);
        }

        // 2. Crisp solid X-axis baseline.
        win.paint_quad(fill(
            Bounds::new(
                point(scale.left, bottom),
                gpui::size(px(scale.width), px(1.)),
            ),
            theme.border_strong,
        ));

        let visible_count = self.series.len();
        let has_fluctuating = self.series.iter().any(|s| !s.is_flat_ceiling);
        let has_focus =
            focused_series.is_some_and(|idx| self.series.iter().any(|s| s.series_index == idx));
        let ordered = |item: &SeriesPaths| usize::from(focused_series == Some(item.series_index));
        let mut draw_order: Vec<usize> = (0..self.series.len()).collect();
        draw_order.sort_by_key(|&i| ordered(&self.series[i]));

        // 3. Multi-series vertical gradient area fills (fade cleanly to 0.0).
        // Flat 100% ceiling lines stay subtle unless focused so they never
        // cast an opaque tinted curtain over fluctuating series underneath.
        for &i in &draw_order {
            let item = &self.series[i];
            let Some(wash) = &item.wash else { continue };
            let color = series_color(item.style, theme);
            let is_focused = focused_series == Some(item.series_index);
            let top_alpha = if is_focused {
                if theme.is_dark { 0.26 } else { 0.18 }
            } else if has_focus {
                if theme.is_dark { 0.025 } else { 0.02 }
            } else if item.is_flat_ceiling && has_fluctuating {
                if theme.is_dark { 0.025 } else { 0.015 }
            } else if visible_count == 1 {
                if theme.is_dark { 0.22 } else { 0.15 }
            } else if visible_count == 2 {
                if theme.is_dark { 0.13 } else { 0.085 }
            } else if theme.is_dark {
                0.085
            } else {
                0.055
            };
            win.paint_path(
                wash.clone(),
                linear_gradient(
                    180.,
                    linear_color_stop(color.opacity(top_alpha), 0.),
                    linear_color_stop(color.opacity(0.), 0.90),
                ),
            );
        }

        // 4. Delicate missing-data gap connectors.
        for &i in &draw_order {
            let item = &self.series[i];
            let Some(gaps) = &item.gaps else { continue };
            let is_focused = focused_series == Some(item.series_index);
            let alpha = if is_focused {
                0.55
            } else if has_focus {
                0.14
            } else {
                0.38
            };
            win.paint_path(gaps.clone(), series_color(item.style, theme).opacity(alpha));
        }

        // 5. Soft emphasis glow + crisp main strokes.
        for &i in &draw_order {
            let item = &self.series[i];
            let color = series_color(item.style, theme);
            let is_focused = focused_series == Some(item.series_index);
            if let Some(glow) = &item.glow {
                let glow_alpha = if is_focused {
                    if theme.is_dark { 0.20 } else { 0.14 }
                } else if !has_focus && visible_count == 1 && theme.is_dark {
                    0.09
                } else {
                    0.0
                };
                if glow_alpha > 0.0 {
                    win.paint_path(glow.clone(), color.opacity(glow_alpha));
                }
            }
            if let Some(line) = &item.line {
                let alpha = if is_focused || !has_focus { 1.0 } else { 0.22 };
                win.paint_path(line.clone(), color.opacity(alpha));
            }
        }

        // 6. Sparse measurement symbols & live terminal anchor dots.
        for &i in &draw_order {
            let item = &self.series[i];
            let is_focused = focused_series == Some(item.series_index);
            let alpha = if is_focused || !has_focus { 1.0 } else { 0.22 };
            let color = series_color(item.style, theme).opacity(alpha);
            for &p in &item.sparse_dots {
                paint_ring_marker(win, p, color, theme.composer, item.style, 3.2);
            }
            if selected.is_none()
                && let Some(end_pt) = item.terminal_dot
            {
                let halo = px(6.5);
                win.paint_quad(
                    fill(
                        Bounds::new(
                            point(end_pt.x - halo, end_pt.y - halo),
                            gpui::size(halo * 2., halo * 2.),
                        ),
                        series_color(item.style, theme).opacity(0.20 * alpha),
                    )
                    .corner_radii(halo),
                );
                paint_ring_marker(win, end_pt, color, theme.composer, 0, 3.6);
            }
        }

        // 7. ECharts axis-pointer dashed crosshair + glowing emphasis dots.
        if let Some(sample) = selected.and_then(|i| data.observations.get(i)) {
            let active_points: Vec<_> = sample
                .values
                .iter()
                .filter(|&&(idx, _)| is_series_visible(visible_mask, idx))
                .map(|&(idx, value)| {
                    let series = &data.series[idx];
                    let p =
                        scale.position(sample.at, data.axes[series.axis].height_fraction(value));
                    (idx, series.style_index, p)
                })
                .collect();

            if !active_points.is_empty() {
                // Horizontal dashed guide aligned to the series closest to pointer Y
                // (or the focused series).
                let guide_point = if let Some(focus_idx) = focused_series {
                    active_points
                        .iter()
                        .find(|&&(idx, _, _)| idx == focus_idx)
                        .or_else(|| active_points.first())
                } else if let Some(py) = pointer_y {
                    let target_y = scale.top + px(py * scale.height);
                    active_points.iter().min_by(|a, b| {
                        f32::from((a.2.y - target_y).abs())
                            .total_cmp(&f32::from((b.2.y - target_y).abs()))
                    })
                } else {
                    active_points.first()
                };

                if let Some(&(_, _, gp)) = guide_point {
                    paint_dashed_hline(
                        win,
                        scale.left,
                        scale.width,
                        gp.y,
                        theme.text_tertiary.opacity(0.32),
                    );
                }

                paint_dashed_vline(
                    win,
                    scale.x(sample.at),
                    scale.top,
                    scale.height,
                    theme.text_tertiary.opacity(0.68),
                );

                for &(idx, style, p) in &active_points {
                    let is_dimmed = has_focus && focused_series != Some(idx);
                    let alpha = if is_dimmed { 0.30 } else { 1.0 };
                    let color = series_color(style, theme);
                    let halo = px(8.5);
                    win.paint_quad(
                        fill(
                            Bounds::new(
                                point(p.x - halo, p.y - halo),
                                gpui::size(halo * 2., halo * 2.),
                            ),
                            color.opacity(0.22 * alpha),
                        )
                        .corner_radii(halo),
                    );
                    paint_ring_marker(win, p, color.opacity(alpha), theme.composer, style, 4.6);
                }
            }
        }
    }
}

fn paint_dashed_vline(win: &mut Window, x: Pixels, top: Pixels, height: f32, color: Hsla) {
    let dash = 3.0_f32;
    let step = 6.0_f32;
    let mut y = 0.0_f32;
    while y < height {
        let len = dash.min(height - y);
        win.paint_quad(fill(
            Bounds::new(point(x, top + px(y)), gpui::size(px(1.), px(len))),
            color,
        ));
        y += step;
    }
}

fn paint_dashed_hline(win: &mut Window, left: Pixels, width: f32, y: Pixels, color: Hsla) {
    let dash = 3.0_f32;
    let step = 7.0_f32;
    let mut x = 0.0_f32;
    while x < width {
        let len = dash.min(width - x);
        win.paint_quad(fill(
            Bounds::new(point(left + px(x), y), gpui::size(px(len), px(1.))),
            color,
        ));
        x += step;
    }
}

#[allow(clippy::too_many_arguments)]
fn sample_readout(
    sample: &Observation,
    history: &QuotaHistory,
    visible_mask: u64,
    focused_series: Option<usize>,
    fraction: f32,
    pointer_y: Option<f32>,
    chart_height: f32,
    span_secs: i64,
    theme: Theme,
) -> Div {
    let stamp = format_local_datetime(
        sample.at,
        if span_secs <= 600 {
            "%Y-%m-%d %H:%M:%S"
        } else {
            "%Y-%m-%d %H:%M"
        },
    );
    let visible_values: Vec<_> = sample
        .values
        .iter()
        .copied()
        .filter(|&(idx, _)| is_series_visible(visible_mask, idx))
        .collect();

    // Position the tooltip vertically near the pointer (or active data points)
    // while keeping it safely inside the plot area.
    let anchor_y_frac = pointer_y.unwrap_or_else(|| {
        if visible_values.is_empty() {
            0.2
        } else {
            let sum: f64 = visible_values
                .iter()
                .map(|&(idx, value)| {
                    let axis = &history.axes[history.series[idx].axis];
                    1.0 - axis.height_fraction(value)
                })
                .sum();
            (sum / visible_values.len() as f64) as f32
        }
    });
    let estimated_height = 44.0 + visible_values.len() as f32 * 24.0;
    let plot_h = (chart_height - PLOT_INSET_TOP - PLOT_INSET_BOTTOM).max(1.0);
    let desired_top = PLOT_INSET_TOP + anchor_y_frac * plot_h - estimated_height * 0.5;
    let max_top = (chart_height - estimated_height - 10.0).max(8.0);
    let top = desired_top.clamp(8.0, max_top);

    div()
        .debug_selector(|| "quota-sample-readout".into())
        .absolute()
        .top(px(top))
        .when(fraction <= 0.55, |el| {
            el.left(gpui::relative(fraction)).ml(px(16.))
        })
        .when(fraction > 0.55, |el| {
            el.right(gpui::relative(1. - fraction)).mr(px(16.))
        })
        .min_w(px(176.))
        .max_w(gpui::relative(0.48))
        .px(px(12.))
        .py(px(9.))
        .rounded(tokens::radius::md())
        .border_1()
        .border_color(theme.border_strong)
        .bg(theme.raised)
        .flex()
        .flex_col()
        .gap(px(6.))
        .text_size(tokens::font::subhead())
        .child(
            div()
                .pb(px(5.))
                .border_b_1()
                .border_color(theme.border)
                .text_size(tokens::font::caption())
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text_secondary)
                .child(stamp),
        )
        .children(visible_values.into_iter().map(|(index, value)| {
            let series = &history.series[index];
            let ink = series_color(series.style_index, theme);
            let is_dimmed = focused_series.is_some_and(|f| f != index);
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(14.))
                .when(is_dimmed, |el| el.opacity(0.45))
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(7.))
                        .child(series_dot(series.style_index, ink, theme.raised))
                        .child(
                            div()
                                .truncate()
                                .text_color(theme.text_secondary)
                                .child(series.label.clone()),
                        ),
                )
                .child(
                    div()
                        .flex_none()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child(series.formatted(value)),
                )
        }))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui::Render;

    use super::*;
    use crate::app::quota::model::{prepare_history, time_ticks};
    use crate::usage::{PlanBalance, PlanUsage, PlanWindow, QuotaSample};

    #[test]
    fn inspector_hits_original_flat_samples_and_ignores_missing_readings() {
        let snapshot = |at, percent: Option<f64>, balance: Option<f64>| QuotaSample {
            at,
            usage: percent.map(|percent| PlanUsage {
                banked_resets: Vec::new(),
                plan_label: None,
                windows: vec![PlanWindow {
                    id: "weekly".into(),
                    label: "Weekly".into(),
                    label_kind: None,
                    percent,
                    resets_at: None,
                }],
                balances: balance
                    .map(|remaining| PlanBalance {
                        label: "Credits".into(),
                        currency: "USD".into(),
                        remaining,
                    })
                    .into_iter()
                    .collect(),
            }),
        };
        let history = prepare_history(
            &[
                snapshot(0, Some(25.), Some(20.)),
                snapshot(100, Some(25.), Some(10.)),
                snapshot(200, Some(25.), None),
                snapshot(300, None, None),
                snapshot(400, Some(50.), Some(5.)),
            ],
            Duration::from_secs(100),
        );
        let scale = PlotScale::new(
            Bounds::new(point(px(15.), px(20.)), gpui::size(px(416.), px(216.))),
            0,
            400,
        );
        assert!(!history.series[0].points.iter().any(|p| p.at == 100));
        // Axis-trigger snapping hits timestamp 100 anywhere vertically.
        for fraction in [0.1, 0.5, 0.75, 0.95] {
            assert_eq!(
                scale.hit_test(&history, u64::MAX, scale.position(100, fraction)),
                Some(100)
            );
        }
        let measured = |i: usize| {
            history.observations[i]
                .values
                .iter()
                .map(|&(lane, value)| history.series[lane].formatted(value))
                .collect::<Vec<_>>()
        };
        assert_eq!(measured(1), ["75%", "10.00 USD"]);
        assert_eq!(measured(2), ["75%"]);
        // Hiding series 0 (Weekly) makes t=200 (which only has Weekly) invisible
        // so hovering at t=200 snaps to neither when inside a gap.
        let only_credits_mask = 1u64 << 1;
        assert_eq!(
            scale.hit_test(&history, only_credits_mask, scale.position(200, 0.5)),
            None
        );
        // Timestamp 300 lies in the middle of a gap between 200 and 400 (dt=200 > 175).
        assert_eq!(
            scale.hit_test(&history, u64::MAX, scale.position(300, 0.625)),
            None
        );
        assert_eq!(
            scale.hit_test(&history, u64::MAX, scale.position(400, 0.25)),
            Some(400)
        );
    }

    #[test]
    fn chart_geometry_keeps_fill_and_curves_out_of_missing_intervals() {
        let samples = [
            (0, 0.),
            (60, 5.),
            (120, 12.),
            (180, 12.),
            (600, 80.),
            (660, 80.),
            (720, 75.),
            (1300, 20.),
        ]
        .map(|(at, percent)| QuotaSample {
            at,
            usage: Some(PlanUsage {
                plan_label: None,
                balances: vec![],
                banked_resets: vec![],
                windows: vec![PlanWindow {
                    id: "daily".into(),
                    label: "Daily".into(),
                    label_kind: None,
                    percent,
                    resets_at: None,
                }],
            }),
        });
        let history = Arc::new(prepare_history(&samples, Duration::from_secs(60)));
        let scale = PlotScale::new(
            Bounds::new(point(px(0.), px(0.)), gpui::size(px(900.), px(300.))),
            0,
            1300,
        );
        let paths = PlotPaths::new(&history, scale, u64::MAX);
        assert_eq!(paths.series.len(), 1);
        let s0 = &paths.series[0];
        assert!(s0.gaps.is_some());
        assert!(!s0.sparse_dots.is_empty());
        assert!(s0.line.is_some() && s0.wash.is_some());
        let mid = scale.x(400);
        assert!(!s0.run_spans.is_empty());
        for &(start, end) in &s0.run_spans {
            assert!(end < mid || start > mid);
        }
        assert!(time_ticks(0, 7 * 86400).len() >= 7);
    }

    #[gpui::test]
    fn plot_opens_readout_on_a_sample_and_clears_it_in_a_gap(cx: &mut gpui::TestAppContext) {
        struct Chart {
            history: Arc<QuotaHistory>,
            exits: usize,
        }
        impl Render for Chart {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size_full()
                    .key_context("Launcher")
                    .on_action(cx.listener(|this, _: &crate::CancelTurn, _, _| this.exits += 1))
                    .child(QuotaPlot {
                        history: self.history.clone(),
                        provider: ProviderKind::Codex,
                        start: 0,
                        end: 1000,
                        ticks: time_ticks(0, 1000),
                        height: 200.,
                        theme: Theme::current(cx),
                        visible_mask: u64::MAX,
                        focused_series: None,
                    })
            }
        }
        let samples = [100, 900].map(|at| QuotaSample {
            at,
            usage: Some(PlanUsage {
                banked_resets: Vec::new(),
                plan_label: None,
                balances: vec![],
                windows: vec![PlanWindow {
                    id: "daily".into(),
                    label: "Daily".into(),
                    label_kind: None,
                    percent: 50.,
                    resets_at: None,
                }],
            }),
        });
        cx.update(|cx| {
            cx.bind_keys([crate::platform::key_binding(
                "escape",
                crate::CancelTurn,
                Some("Launcher"),
                cx,
            )]);
        });
        let (view, cx) = cx.add_window_view(|_, _| Chart {
            history: Arc::new(prepare_history(&samples, Duration::from_secs(300))),
            exits: 0,
        });
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        let scale = PlotScale::new(cx.debug_bounds("quota-sample-plot").unwrap(), 0, 1000);
        for (at, visible) in [(100, true), (500, false), (900, true)] {
            cx.simulate_mouse_move(scale.position(at, 0.5), None, gpui::Modifiers::none());
            cx.run_until_parked();
            assert_eq!(cx.debug_bounds("quota-sample-readout").is_some(), visible);
        }
        cx.simulate_mouse_move(scale.position(500, 0.5), None, gpui::Modifiers::none());
        cx.update(|window, cx| window.focus_next(cx));
        cx.run_until_parked();
        cx.update(|window, cx| assert!(window.focused(cx).is_some()));
        cx.simulate_keystrokes("home");
        cx.run_until_parked();
        assert!(cx.debug_bounds("quota-sample-readout").is_some());
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(cx.debug_bounds("quota-sample-readout").is_none());
        view.read_with(cx, |chart, _| assert_eq!(chart.exits, 0));
        cx.simulate_keystrokes("escape");
        view.read_with(cx, |chart, _| assert_eq!(chart.exits, 1));
        cx.simulate_click(scale.position(500, 0.5), gpui::Modifiers::none());
        cx.simulate_keystrokes("end left");
        assert!(cx.debug_bounds("quota-sample-readout").is_some());
    }
}
