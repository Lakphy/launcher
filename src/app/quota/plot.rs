//! GPUI canvas plotting, cached path geometry, keyboard/pointer sample
//! inspector, and time ruler for the Quota history chart.
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    App, Bounds, Context, Div, FocusHandle, FontWeight, Hsla, IntoElement, KeyDownEvent,
    MouseMoveEvent, PathBuilder, Pixels, RenderOnce, SharedString, TextRun, Window, canvas, div,
    fill, linear_color_stop, linear_gradient, point, prelude::*, px,
};

use crate::model::ProviderKind;
use crate::theme::{Theme, sp};
use crate::ui::tokens;

use super::model::{Observation, QuotaAxis, QuotaHistory, Reading, format_local_datetime};

const PLOT_INSET_Y: f32 = 20.;

// Color and marker shape are shared by the plot and its legend. Dashes
// always indicate missing observations, regardless of the series.
pub(super) fn series_color(index: usize, theme: Theme) -> Hsla {
    let colors = if theme.is_dark {
        [0x86a6ff, 0x50c9b4, 0xecae70, 0xbd9bf2, 0xef92ad, 0x71c3e8]
    } else {
        [0x466bce, 0x168579, 0xb0682c, 0x865dba, 0xb44f77, 0x277a9a]
    };
    gpui::rgb(colors[index % colors.len()]).into()
}

pub(super) fn series_key(style: usize, ink: Hsla) -> impl IntoElement {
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
            paint_marker(win, mid, ink, style);
        },
    )
    .w(px(19.))
    .h(px(10.))
}

fn paint_marker(win: &mut Window, p: gpui::Point<Pixels>, ink: Hsla, style: usize) {
    let r = px(3.5);
    match style % 4 {
        0 | 1 => win.paint_quad(
            fill(
                Bounds::new(point(p.x - r, p.y - r), gpui::size(r * 2., r * 2.)),
                ink,
            )
            .corner_radii(if style % 4 == 0 { r } else { px(0.) }),
        ),
        shape => {
            let mut path = PathBuilder::fill();
            path.move_to(point(p.x, p.y - r));
            if shape == 2 {
                path.line_to(point(p.x + r, p.y));
                path.line_to(point(p.x, p.y + r));
                path.line_to(point(p.x - r, p.y));
            } else {
                path.line_to(point(p.x + r, p.y + r));
                path.line_to(point(p.x - r, p.y + r));
            }
            path.close();
            if let Ok(path) = path.build() {
                win.paint_path(path, ink);
            }
        }
    }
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
            left: bounds.origin.x + px(4.),
            top: bounds.origin.y + px(PLOT_INSET_Y),
            width: (f32::from(bounds.size.width) - 8.).max(0.),
            height: (f32::from(bounds.size.height) - 2. * PLOT_INSET_Y).max(0.),
        }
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

    fn hit_test(&self, history: &QuotaHistory, pointer: gpui::Point<Pixels>) -> Option<i64> {
        const RADIUS: f32 = 8.;
        if self.width <= 0. || self.height <= 0. {
            return None;
        }
        let samples = &history.observations;
        let first = samples.partition_point(|s| self.x(s.at) < pointer.x - px(RADIUS));
        let mut closest = None;
        let mut distance = RADIUS * RADIUS;
        for sample in &samples[first..] {
            if self.x(sample.at) > pointer.x + px(RADIUS) {
                break;
            }
            for &(index, value) in &sample.values {
                let axis = &history.axes[history.series[index].axis];
                let p = self.position(sample.at, axis.height_fraction(value));
                let dx = f32::from(p.x - pointer.x);
                let dy = f32::from(p.y - pointer.y);
                let d = dx * dx + dy * dy;
                if d <= distance {
                    distance = d;
                    closest = Some(sample.at);
                }
            }
        }
        closest
    }
}

struct SampleInspector {
    at: Option<i64>,
    focus: FocusHandle,
}

impl SampleInspector {
    fn select(&mut self, at: Option<i64>, cx: &mut Context<Self>) {
        if self.at != at {
            self.at = at;
            cx.notify();
        }
    }
}

#[derive(IntoElement)]
pub(super) struct QuotaPlot {
    pub(super) history: Arc<QuotaHistory>,
    pub(super) ticks: Arc<[SharedString]>,
    pub(super) provider: ProviderKind,
    pub(super) start: i64,
    pub(super) end: i64,
    pub(super) height: f32,
    pub(super) theme: Theme,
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
        } = self;
        let inspector =
            window.use_keyed_state(("quota-inspector", provider as usize), cx, |window, cx| {
                let focus = cx.focus_handle();
                cx.on_blur(&focus, window, |this: &mut SampleInspector, _, cx| {
                    this.select(None, cx)
                })
                .detach();
                SampleInspector { at: None, focus }
            });
        let selected = inspector.read(cx).at.and_then(|at| {
            history
                .observations
                .binary_search_by_key(&at, |s| s.at)
                .ok()
        });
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
                        p.scale != scale || p.history.as_ptr() != Arc::as_ptr(&data)
                    });
                    if rebuild {
                        *paths = Some(PlotPaths::new(&data, scale));
                    }
                    paths.as_ref().unwrap().paint(&data, selected, theme, win);
                });
            },
        )
        .size_full();
        let mouse = inspector.clone();
        let leave = inspector.clone();
        let mouse_data = Arc::clone(&history);
        let key_data = Arc::clone(&history);
        let plot = div()
            .id("quota-sample-plot")
            .debug_selector(|| "quota-sample-plot".into())
            .relative()
            .w_full()
            .h(px(height))
            .rounded(tokens::radius::sm())
            .border_1()
            .border_color(gpui::transparent_black())
            .track_focus(&inspector.read(cx).focus)
            .tab_index(0)
            .tab_stop(true)
            .focus_visible(|s| s.border_color(theme.accent))
            .on_mouse_move(move |event: &MouseMoveEvent, _, cx| {
                let at = geometry
                    .get()
                    .and_then(|scale| scale.hit_test(&mouse_data, event.position));
                mouse.update(cx, |s, cx| s.select(at, cx));
            })
            .on_hover(move |inside, _, cx| {
                if !inside {
                    leave.update(cx, |s, cx| s.select(None, cx));
                }
            })
            .on_key_down(move |event: &KeyDownEvent, _, cx| {
                if event.keystroke.modifiers.modified() {
                    return;
                }
                let samples = &key_data.observations;
                if samples.is_empty() {
                    return;
                }
                let last = samples.len() - 1;
                let next = match event.keystroke.key.as_str() {
                    "left" => Some(selected.map_or(last, |i| i.saturating_sub(1))),
                    "right" => Some(selected.map_or(0, |i| (i + 1).min(last))),
                    "home" => Some(0),
                    "end" => Some(last),
                    "escape" if selected.is_some() => None,
                    _ => return,
                };
                inspector.update(cx, |s, cx| s.select(next.map(|i| samples[i].at), cx));
                cx.stop_propagation();
            })
            .child(plot)
            .when_some(selected, |el, index| {
                let sample = &history.observations[index];
                let span = (end - start).max(1) as f32;
                let fraction = ((sample.at - start) as f32 / span).clamp(0.0, 1.0);
                el.child(sample_readout(sample, &history, fraction, theme))
            });
        let ruler = |axis: &QuotaAxis| {
            div()
                .h(px(height))
                .py(px(PLOT_INSET_Y - 8.))
                .flex_none()
                .flex()
                .flex_col()
                .justify_between()
                .text_right()
                .text_size(tokens::font::caption())
                .children((0..=4).rev().map(|step| {
                    let mut label = axis.tick(step);
                    if step == 4
                        && let Some(unit) = &axis.currency
                    {
                        label.push(' ');
                        label.push_str(unit);
                    }
                    div()
                        .h(px(16.))
                        .flex()
                        .items_center()
                        .justify_end()
                        .child(label)
                }))
        };
        div()
            .w_full()
            .flex()
            .items_start()
            .gap(px(8.))
            .child(ruler(&history.axes[0]))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(plot)
                    .child(time_ruler(ticks, theme)),
            )
            .children(history.axes.iter().skip(1).map(ruler))
    }
}

// Use measured glyph widths, including the user's UI font size. Reserve
// space for the last label before painting intermediate timestamps.
fn time_ruler(labels: Arc<[SharedString]>, theme: Theme) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, win, cx| {
            if labels.is_empty() {
                return;
            }
            let font = win.text_style().font();
            let size = sp(11.).to_pixels(win.rem_size());
            let left = bounds.left() + px(4.);
            let width = (bounds.size.width - px(8.)).max(px(0.));
            let shape = |label: SharedString| {
                let run = TextRun {
                    len: label.len(),
                    font: font.clone(),
                    color: theme.text_secondary,
                    ..Default::default()
                };
                win.text_system().shape_line(label, size, &[run], None)
            };
            let lines: Vec<_> = labels.iter().cloned().map(shape).collect();
            let last = lines.len() - 1;
            if last == 0 {
                return;
            }
            let last_left = width - lines[last].width;
            let clearance = size * 1.4;
            let max_width = lines
                .iter()
                .map(|line| line.width)
                .max()
                .unwrap_or_default();
            let step = (f32::from(max_width + clearance) * last as f32 / f32::from(width).max(1.))
                .ceil()
                .max(1.) as usize;
            let mut occupied = -clearance;
            for (i, line) in lines.iter().enumerate() {
                if line.width > width || (i != last && i % step != 0) {
                    continue;
                }
                let offset = (width * (i as f32 / last as f32) - line.width * 0.5)
                    .clamp(px(0.), width - line.width);
                if offset < occupied + clearance
                    || (i > 0 && i < last && offset + line.width + clearance > last_left)
                {
                    continue;
                }
                occupied = offset + line.width;
                let _ = line.paint(
                    point(left + offset, bounds.top()),
                    bounds.size.height,
                    gpui::TextAlign::Left,
                    None,
                    win,
                    cx,
                );
            }
        },
    )
    .w_full()
    .h(sp(16.))
}

struct PlotPaths {
    scale: PlotScale,
    history: std::sync::Weak<QuotaHistory>,
    lines: Vec<(usize, gpui::Path<Pixels>)>,
    gaps: Vec<(usize, gpui::Path<Pixels>)>,
    wash: Option<(usize, gpui::Path<Pixels>)>,
    dots: Vec<(usize, gpui::Point<Pixels>)>,
}

impl PlotPaths {
    fn new(data: &Arc<QuotaHistory>, scale: PlotScale) -> Self {
        let mut paths = Self {
            scale,
            history: Arc::downgrade(data),
            lines: Vec::new(),
            gaps: Vec::new(),
            wash: None,
            dots: Vec::new(),
        };
        if scale.width <= 0. || scale.height <= 0. {
            return paths;
        }
        for (index, series) in data.series.iter().enumerate() {
            let axis = &data.axes[series.axis];
            let pos = |p: &Reading| scale.position(p.at, axis.height_fraction(p.value));
            let style = series.style_index;
            let mut line = PathBuilder::stroke(px(2.25));
            let mut wash = (index == 0).then(PathBuilder::fill);
            let mut previous_end = None;
            for run in series.points.chunk_by(|_, next| !next.gap) {
                let first = pos(&run[0]);
                let last = pos(run.last().unwrap());
                if let Some(before) = previous_end {
                    let mut gap = PathBuilder::stroke(px(1.5)).dash_array(&[px(4.), px(4.)]);
                    gap.move_to(before);
                    gap.line_to(first);
                    if let Ok(path) = gap.build() {
                        paths.gaps.push((style, path));
                    }
                }
                previous_end = Some(last);
                if run.len() == 1 {
                    paths.dots.push((style, first));
                    continue;
                }
                line.move_to(first);
                if let Some(fill) = &mut wash {
                    fill.move_to(first);
                }
                for pair in run.windows(2) {
                    let (a, b) = (&pair[0], &pair[1]);
                    let from = pos(a);
                    let to = pos(b);
                    let draw = |path: &mut PathBuilder| {
                        if a.value == b.value || run.len() == 2 {
                            path.line_to(to);
                        } else {
                            let dx = (to.x - from.x) / 3.;
                            let dy = (b.at - a.at) as f32 * scale.height / 3.;
                            path.cubic_bezier_to(
                                to,
                                point(from.x + dx, from.y - px(a.slope * dy)),
                                point(to.x - dx, to.y + px(b.slope * dy)),
                            );
                        }
                    };
                    draw(&mut line);
                    if let Some(fill) = &mut wash {
                        draw(fill);
                    }
                }
                if let Some(fill) = &mut wash {
                    let bottom = scale.top + px(scale.height);
                    fill.line_to(point(last.x, bottom));
                    fill.line_to(point(first.x, bottom));
                    fill.close();
                }
            }
            if let Some(fill) = wash
                && let Ok(path) = fill.build()
                && !path.vertices.is_empty()
            {
                paths.wash = Some((style, path));
            }
            if let Ok(path) = line.build()
                && !path.vertices.is_empty()
            {
                paths.lines.push((style, path));
            }
        }
        paths
    }

    fn paint(&self, data: &QuotaHistory, selected: Option<usize>, theme: Theme, win: &mut Window) {
        let scale = self.scale;
        for tick in 0..=4 {
            win.paint_quad(fill(
                Bounds::new(
                    point(scale.left, scale.top + px(tick as f32 * scale.height / 4.)),
                    gpui::size(px(scale.width), px(1.)),
                ),
                theme.border,
            ));
        }
        if let Some((style, path)) = &self.wash {
            let color = series_color(*style, theme);
            win.paint_path(
                path.clone(),
                linear_gradient(
                    180.,
                    linear_color_stop(color.opacity(0.14), 0.),
                    linear_color_stop(color.opacity(0.012), 1.),
                ),
            );
        }
        for (style, path) in &self.gaps {
            win.paint_path(path.clone(), series_color(*style, theme).opacity(0.65));
        }
        for (style, path) in &self.lines {
            win.paint_path(path.clone(), series_color(*style, theme));
        }
        for &(style, p) in &self.dots {
            paint_marker(win, p, series_color(style, theme), style);
        }
        if let Some(sample) = selected.and_then(|i| data.observations.get(i)) {
            win.paint_quad(fill(
                Bounds::new(
                    point(scale.x(sample.at), scale.top),
                    gpui::size(px(1.), px(scale.height)),
                ),
                theme.text_tertiary.opacity(0.55),
            ));
            for &(index, value) in &sample.values {
                let series = &data.series[index];
                let p = scale.position(sample.at, data.axes[series.axis].height_fraction(value));
                let color = series_color(series.style_index, theme);
                for (r, fill_color) in [(8., color.opacity(0.16)), (5., theme.composer)] {
                    win.paint_quad(
                        fill(
                            Bounds::new(
                                point(p.x - px(r), p.y - px(r)),
                                gpui::size(px(r * 2.), px(r * 2.)),
                            ),
                            fill_color,
                        )
                        .corner_radii(px(r)),
                    );
                }
                paint_marker(win, p, color, series.style_index);
            }
        }
    }
}

fn sample_readout(
    sample: &Observation,
    history: &QuotaHistory,
    fraction: f32,
    theme: Theme,
) -> Div {
    let stamp = format_local_datetime(sample.at, "%Y-%m-%d %H:%M:%S");
    div()
        .debug_selector(|| "quota-sample-readout".into())
        .absolute()
        .top(px(6.))
        .when(fraction <= 0.5, |el| {
            el.left(gpui::relative(fraction)).ml(px(12.))
        })
        .when(fraction > 0.5, |el| {
            el.right(gpui::relative(1. - fraction)).mr(px(12.))
        })
        .max_w(gpui::relative(0.5))
        .px(px(10.))
        .py(px(7.))
        .rounded(crate::ui::tokens::radius::sm())
        .border_1()
        .border_color(theme.border_strong)
        .bg(theme.composer)
        .flex()
        .flex_col()
        .gap(px(4.))
        .text_size(tokens::font::subhead())
        .child(
            div()
                .text_color(theme.text_secondary)
                .child(tr!("quota.measured", time = stamp)),
        )
        .children(sample.values.iter().map(|&(index, value)| {
            let series = &history.series[index];
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(series_key(
                            series.style_index,
                            series_color(series.style_index, theme),
                        ))
                        .child(series.label.clone()),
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
    use crate::app::quota::model::{prepare_history, time_labels};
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
            Bounds::new(point(px(15.), px(20.)), gpui::size(px(408.), px(216.))),
            0,
            400,
        );
        assert!(!history.series[0].points.iter().any(|p| p.at == 100));
        for fraction in [0.75, 0.5] {
            assert_eq!(
                scale.hit_test(&history, scale.position(100, fraction)),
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
        assert_eq!(scale.hit_test(&history, scale.position(200, 0.5)), None);
        assert_eq!(scale.hit_test(&history, scale.position(300, 0.625)), None);
        assert_eq!(
            scale.hit_test(&history, scale.position(400, 0.25)),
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
        let paths = PlotPaths::new(&history, scale);
        assert_eq!(paths.gaps.len(), 2);
        assert_eq!(paths.dots.len(), 1);
        let mid = scale.x(400);
        for path in [&paths.lines[0].1, &paths.wash.as_ref().unwrap().1] {
            assert!(!path.vertices.is_empty());
            for tri in path.vertices.chunks_exact(3) {
                assert!(
                    tri.iter().all(|v| v.xy_position.x < mid)
                        || tri.iter().all(|v| v.xy_position.x > mid)
                );
            }
        }
        assert_eq!(time_labels(0, 7 * 86400).len(), 8);
    }

    #[gpui::test]
    fn plot_opens_readout_on_a_sample_and_clears_it_in_a_gap(cx: &mut gpui::TestAppContext) {
        struct Chart(Arc<QuotaHistory>);
        impl Render for Chart {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                QuotaPlot {
                    history: self.0.clone(),
                    provider: ProviderKind::Codex,
                    start: 0,
                    end: 1000,
                    ticks: time_labels(0, 1000),
                    height: 200.,
                    theme: Theme::current(cx),
                }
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
        let chart = Chart(Arc::new(prepare_history(
            &samples,
            Duration::from_secs(300),
        )));
        let (_view, cx) = cx.add_window_view(|_, _| chart);
        cx.run_until_parked();
        let scale = PlotScale::new(cx.debug_bounds("quota-sample-plot").unwrap(), 0, 1000);
        for (at, visible) in [(100, true), (500, false), (900, true)] {
            cx.simulate_mouse_move(scale.position(at, 0.5), None, gpui::Modifiers::none());
            cx.run_until_parked();
            assert_eq!(cx.debug_bounds("quota-sample-readout").is_some(), visible);
        }
    }
}
