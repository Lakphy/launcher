//! Pure data preparation for quota history charts: time-window filtering,
//! retained pre-window anchors, gap detection, multi-unit axes, and monotone
//! spline tangents. Runs off the UI thread with no GPUI rendering dependencies.
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{
    DateTime, Datelike as _, Local, NaiveDate, NaiveDateTime, TimeZone as _, Timelike as _,
};
use gpui::SharedString;

use crate::model::ProviderKind;
use crate::usage::{BankedResets, PlanUsage, QuotaSample};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum QuotaRange {
    Hours(u8),
    Week,
    Custom { start: i64, end: i64 },
}

impl QuotaRange {
    pub(super) const CHOICES: [Self; 4] =
        [Self::Hours(1), Self::Hours(6), Self::Hours(24), Self::Week];

    pub(super) fn bounds(self, now: i64) -> (i64, i64) {
        match self {
            Self::Hours(n) => (now - i64::from(n) * 3600, now),
            Self::Week => (now - 7 * 86400, now),
            Self::Custom { start, end } => (start, end),
        }
    }

    pub(super) fn short_label(self) -> String {
        match self {
            Self::Hours(1) => tr!("quota.range_1h"),
            Self::Hours(6) => tr!("quota.range_6h"),
            Self::Hours(24) => tr!("quota.range_24h"),
            Self::Week => tr!("quota.range_7d"),
            Self::Custom { .. } => tr!("quota.range_custom_short"),
            Self::Hours(count) => tr!("quota.last_hours", count = count),
        }
    }

    pub(super) fn prepare(self, samples: &[QuotaSample], cadence: Duration, now: i64) -> QuotaView {
        let (start, end) = self.bounds(now);
        let first = samples.partition_point(|s| s.at < start);
        let past_end = samples.partition_point(|s| s.at <= end);
        let visible = &samples[first..past_end];
        let resets = visible
            .iter()
            .rev()
            .find_map(|s| s.usage.as_ref().map(|p| (s.at, p.banked_resets.clone())));
        // Keep the retained pre-window anchor available so a tab prioritized
        // for having observations never appears empty when its latest reading
        // predates the chosen range.
        let anchor = samples[..first].iter().rev().find_map(|s| {
            s.usage
                .as_ref()
                .filter(|plan| plan.has_quota())
                .map(|usage| QuotaAnchor {
                    at: s.at,
                    usage: usage.clone(),
                })
        });
        QuotaView {
            history: Arc::new(prepare_history(visible, cadence)),
            ticks: time_ticks(start, end),
            resets,
            anchor,
            start,
            end,
        }
    }
}

pub(super) fn parse_custom_range(from: &str, until: &str) -> Option<QuotaRange> {
    let bound = |text: &str, end: bool| {
        let text = text.trim();
        let local = if let Ok(day) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
            let (h, m, s) = if end { (23, 59, 59) } else { (0, 0, 0) };
            day.and_hms_opt(h, m, s)?
        } else {
            NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M").ok()?
                + chrono::Duration::seconds(if end { 59 } else { 0 })
        };
        let result = Local.from_local_datetime(&local);
        (if end {
            result.latest()
        } else {
            result.earliest()
        })
        .map(|d| d.timestamp())
    };
    let (start, end) = (bound(from, false)?, bound(until, true)?);
    (start < end).then_some(QuotaRange::Custom { start, end })
}

pub(super) fn format_local_datetime(at: i64, format: &str) -> String {
    DateTime::from_timestamp(at, 0)
        .map(|t| t.with_timezone(&Local).format(format).to_string())
        .unwrap_or_default()
}

pub(super) fn local_stamp(at: i64) -> String {
    format_local_datetime(at, "%m-%d %H:%M")
}

/// Formats both the exact local reset time and the remaining countdown for a
/// quota card (e.g. `17:15 重置 · 还有 1 小时 11 分钟` or
/// `12月20日 23:43 重置 · 还有 2 天 7 小时`).
pub(super) fn quota_reset_summary(resets_at: i64, now: i64) -> String {
    let delta = (resets_at - now).max(1);
    let total_minutes = (delta + 59) / 60;
    let remaining = if total_minutes < 60 {
        tr!("quota.remaining_minutes", minutes = total_minutes)
    } else if total_minutes < 24 * 60 {
        let hours = total_minutes / 60;
        let minutes = total_minutes % 60;
        if minutes == 0 {
            tr!("quota.remaining_hours", hours = hours)
        } else {
            tr!(
                "quota.remaining_hours_minutes",
                hours = hours,
                minutes = minutes
            )
        }
    } else {
        let days = total_minutes / (24 * 60);
        let hours = (total_minutes % (24 * 60)) / 60;
        if hours == 0 {
            tr!("quota.remaining_days", days = days)
        } else {
            tr!("quota.remaining_days_hours", days = days, hours = hours)
        }
    };
    let when = match (
        DateTime::from_timestamp(resets_at, 0).map(|t| t.with_timezone(&Local)),
        DateTime::from_timestamp(now, 0).map(|t| t.with_timezone(&Local)),
    ) {
        (Some(reset_dt), Some(now_dt)) if reset_dt.date_naive() == now_dt.date_naive() => {
            reset_dt.format("%H:%M").to_string()
        }
        (Some(reset_dt), _) if crate::i18n::uses_east_asian_date_format() => {
            format!(
                "{}月{}日 {}",
                reset_dt.month(),
                reset_dt.day(),
                reset_dt.format("%H:%M")
            )
        }
        (Some(reset_dt), _) => reset_dt.format("%b %-d %H:%M").to_string(),
        _ => String::new(),
    };
    if when.is_empty() {
        remaining
    } else {
        tr!("quota.reset_both", when = when, remaining = remaining)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TimeTick {
    pub(super) at: i64,
    pub(super) label: SharedString,
    /// Marks local midnight / date boundaries so intraday axes can emphasize
    /// day transitions the way ECharts' time axis does.
    pub(super) emphasized: bool,
}

pub(super) struct QuotaAnchor {
    pub(super) at: i64,
    pub(super) usage: PlanUsage,
}

pub(super) struct QuotaView {
    pub(super) ticks: Arc<[TimeTick]>,
    pub(super) resets: Option<(i64, Vec<BankedResets>)>,
    pub(super) anchor: Option<QuotaAnchor>,
    pub(super) history: Arc<QuotaHistory>,
    pub(super) start: i64,
    pub(super) end: i64,
}

pub(super) struct QuotaHistory {
    pub(super) series: Vec<Series>,
    pub(super) axes: Vec<QuotaAxis>,
    // Full observations survive the line simplification used for painting.
    pub(super) observations: Vec<Observation>,
    pub(super) gap_threshold_secs: i64,
}

pub(super) struct Observation {
    pub(super) at: i64,
    pub(super) values: Vec<(usize, f64)>, // series index and measured remaining quota
}

pub(super) struct QuotaAxis {
    pub(super) currency: Option<String>,
    pub(super) min: f64,
    pub(super) max: f64,
    pub(super) ticks: Vec<f64>,
}

impl QuotaAxis {
    pub(super) fn height_fraction(&self, value: f64) -> f64 {
        let span = self.max - self.min;
        if span <= 0. {
            0.
        } else {
            ((value - self.min) / span).clamp(0., 1.)
        }
    }

    pub(super) fn format_tick(&self, value: f64) -> String {
        let value = if value.abs() < 1e-9 { 0. } else { value };
        if self.currency.is_none() {
            return format!("{value:.0}%");
        }
        let intervals = self.ticks.len().saturating_sub(1).max(1) as f64;
        let step = ((self.max - self.min) / intervals).abs().max(1e-9);
        let precision = if step >= 1. && (step - step.round()).abs() < 1e-6 {
            0
        } else {
            (1. - step.log10().floor()).clamp(0., 6.) as usize
        };
        let raw = format!("{value:.precision$}");
        if precision > 0 && raw.contains('.') {
            raw.trim_end_matches('0').trim_end_matches('.').to_owned()
        } else {
            raw
        }
    }
}

pub(super) struct Series {
    pub(super) key: String,
    pub(super) style_index: usize,
    pub(super) axis: usize,
    pub(super) label: String,
    pub(super) currency: Option<String>,
    pub(super) points: Vec<Reading>,
    pub(super) reset: Option<i64>,
    pub(super) bounds: (f64, f64),
    pub(super) observed_bounds: (f64, f64),
    pub(super) first_value: f64,
    pub(super) raw_point_count: usize,
}

#[derive(Clone, Copy)]
pub(super) struct Reading {
    pub(super) at: i64,
    pub(super) value: f64,
    pub(super) gap: bool,
}

impl Series {
    pub(super) fn formatted(&self, value: f64) -> String {
        match &self.currency {
            Some(unit) => format!("{value:.2} {unit}"),
            None => format!("{value:.0}%"),
        }
    }

    pub(super) fn formatted_compact(&self, value: f64) -> String {
        match &self.currency {
            Some(unit) => {
                let raw = format!("{value:.2}");
                let trimmed = raw.trim_end_matches('0').trim_end_matches('.');
                format!("{trimmed} {unit}")
            }
            None => format!("{value:.0}%"),
        }
    }

    pub(super) fn formatted_delta(&self, delta: f64) -> Option<String> {
        let epsilon = if self.currency.is_some() { 0.005 } else { 0.5 };
        if delta.abs() < epsilon {
            return None;
        }
        let sign = if delta > 0. { "+" } else { "−" };
        let abs = delta.abs();
        Some(match &self.currency {
            Some(unit) => {
                let raw = format!("{abs:.2}");
                let trimmed = raw.trim_end_matches('0').trim_end_matches('.');
                format!("{sign}{trimmed} {unit}")
            }
            None => format!("{sign}{abs:.0}%"),
        })
    }
}

fn nice_axis_bounds(raw_min: f64, raw_max: f64, target_steps: usize) -> (f64, f64, Vec<f64>) {
    if !raw_min.is_finite() || !raw_max.is_finite() || raw_max <= raw_min {
        let min = if raw_min.is_finite() { raw_min } else { 0. };
        let max = min + 1.;
        let ticks = (0..=4).map(|i| min + i as f64 * 0.25).collect();
        return (min, max, ticks);
    }
    let raw_step = (raw_max - raw_min) / target_steps.max(1) as f64;
    let magnitude = 10.0_f64.powf(raw_step.log10().floor());
    let normalized = raw_step / magnitude;
    let step = if normalized <= 1.0 {
        1.0
    } else if normalized <= 2.0 {
        2.0
    } else if normalized <= 2.5 {
        2.5
    } else if normalized <= 5.0 {
        5.0
    } else {
        10.0
    } * magnitude;
    let min = (raw_min / step).floor() * step;
    let max = (raw_max / step).ceil() * step;
    let count = ((max - min) / step).round().clamp(1., 8.) as usize;
    let ticks = (0..=count).map(|i| min + step * i as f64).collect();
    (min, max, ticks)
}

pub(super) fn prepare_history(samples: &[QuotaSample], cadence: Duration) -> QuotaHistory {
    let cadence_secs = cadence.as_secs() as i64;
    let gap_threshold_secs = cadence_secs + (cadence_secs / 4).max(75);
    let mut series = Vec::<Series>::new();
    let mut observations = Vec::with_capacity(samples.len());
    let mut previous = HashMap::<String, (usize, usize)>::new();
    for (index, sample) in samples.iter().enumerate() {
        let Some(plan) = &sample.usage else { continue };
        let mut values = Vec::with_capacity(plan.windows.len() + plan.balances.len());
        let mut append =
            |id: String, label: String, currency: Option<String>, value: f64, reset| {
                if !value.is_finite() {
                    return;
                }
                let entry = previous.entry(id.clone()).or_insert_with(|| {
                    series.push(Series {
                        key: id,
                        style_index: series.len(),
                        axis: 0,
                        label: label.clone(),
                        bounds: if currency.is_some() {
                            (0., 0.)
                        } else {
                            (0., 100.)
                        },
                        observed_bounds: (value, value),
                        first_value: value,
                        raw_point_count: 0,
                        currency,
                        points: Vec::new(),
                        reset,
                    });
                    (series.len() - 1, index)
                });
                values.push((entry.0, value));
                let lane = &mut series[entry.0];
                lane.label = label;
                lane.reset = reset;
                lane.bounds = (lane.bounds.0.min(value), lane.bounds.1.max(value));
                lane.observed_bounds = (
                    lane.observed_bounds.0.min(value),
                    lane.observed_bounds.1.max(value),
                );
                lane.raw_point_count += 1;
                let points = &mut lane.points;
                let gap = points
                    .last()
                    .is_some_and(|p| index > entry.1 + 1 || sample.at - p.at > gap_threshold_secs);
                // A week of unchanged readings paints as one horizontal segment.
                // Keep both endpoints, including either side of every gap.
                if !gap
                    && let [.., before, last] = points.as_slice()
                    && !last.gap
                    && before.value == value
                    && last.value == value
                {
                    points.pop();
                }
                points.push(Reading {
                    at: sample.at,
                    value,
                    gap,
                });
                entry.1 = index;
            };
        for lane in &plan.windows {
            let id = if lane.id.is_empty() {
                &lane.label
            } else {
                &lane.id
            };
            append(
                format!("limit:{id}"),
                lane.display_label(),
                None,
                (100. - lane.percent).clamp(0., 100.),
                lane.resets_at,
            );
        }
        for balance in &plan.balances {
            append(
                format!("balance:{}:{}", balance.currency, balance.label),
                balance.display_label(),
                Some(balance.display_unit()),
                balance.remaining,
                None,
            );
        }
        if !values.is_empty() {
            observations.push(Observation {
                at: sample.at,
                values,
            });
        }
    }
    // Keep currently reported lanes ahead of retired ones while retaining the
    // provider's order when several were seen in the same snapshot.
    series.sort_by_key(|s| std::cmp::Reverse(s.points.last().map(|p| p.at)));
    let mut axes = Vec::new();
    if series.iter().any(|s| s.currency.is_none()) {
        axes.push(QuotaAxis {
            currency: None,
            min: 0.,
            max: 100.,
            ticks: vec![0., 25., 50., 75., 100.],
        });
    }
    for lane in &mut series {
        lane.axis = match axes.iter().position(|axis| axis.currency == lane.currency) {
            Some(index) => index,
            None => {
                axes.push(QuotaAxis {
                    currency: lane.currency.clone(),
                    min: 0.,
                    max: 0.,
                    ticks: Vec::new(),
                });
                axes.len() - 1
            }
        };
        let axis = &mut axes[lane.axis];
        axis.min = axis.min.min(lane.bounds.0);
        axis.max = axis.max.max(lane.bounds.1);
    }
    for axis in &mut axes {
        if axis.currency.is_some() {
            let (min, max, ticks) = nice_axis_bounds(axis.min, axis.max, 4);
            axis.min = min;
            axis.max = max;
            axis.ticks = ticks;
        }
    }
    let mut sorted_index = vec![0; series.len()];
    for (index, lane) in series.iter().enumerate() {
        sorted_index[lane.style_index] = index;
    }
    for sample in &mut observations {
        for (series, _) in &mut sample.values {
            *series = sorted_index[*series];
        }
    }
    QuotaHistory {
        series,
        axes,
        observations,
        gap_threshold_secs,
    }
}

/// Calendar- and clock-aligned X-axis ticks in the user's local timezone,
/// matching ECharts' time-axis formatting (date labels at local midnight,
/// round clock marks intraday).
pub(super) fn time_ticks(start: i64, end: i64) -> Arc<[TimeTick]> {
    let span = (end - start).max(1);
    let mut ticks = Vec::new();
    if let Some(start_dt) = DateTime::from_timestamp(start, 0).map(|t| t.with_timezone(&Local)) {
        if span > 259_200 {
            let day_step = ((span / 86_400) / 8).max(1);
            let mut date = start_dt.date_naive();
            if start_dt.num_seconds_from_midnight() > 0 {
                if let Some(next) = date.succ_opt() {
                    date = next;
                }
            }
            while let Some(naive) = date.and_hms_opt(0, 0, 0) {
                let Some(local) = Local.from_local_datetime(&naive).earliest() else {
                    break;
                };
                let at = local.timestamp();
                if at > end {
                    break;
                }
                if at >= start {
                    ticks.push(TimeTick {
                        at,
                        label: date.format("%m-%d").to_string().into(),
                        emphasized: false,
                    });
                }
                let Some(next) = date.checked_add_days(chrono::Days::new(day_step as u64)) else {
                    break;
                };
                date = next;
            }
        } else {
            let (step_secs, time_fmt, mark_midnight) = match span {
                0..=180 => (30_i64, "%H:%M:%S", false),
                181..=600 => (60, "%H:%M", false),
                601..=4_500 => (600, "%H:%M", false),
                4_501..=25_200 => (3_600, "%H:%M", true),
                25_201..=54_000 => (7_200, "%H:%M", true),
                54_001..=108_000 => (14_400, "%H:%M", true),
                _ => (43_200, "%H:%M", true),
            };
            let secs_since_midnight = start_dt.num_seconds_from_midnight() as i64;
            let rem = secs_since_midnight % step_secs;
            let mut at = if rem == 0 {
                start
            } else {
                start + (step_secs - rem)
            };
            while at <= end {
                if let Some(dt) = DateTime::from_timestamp(at, 0).map(|t| t.with_timezone(&Local)) {
                    let is_midnight = mark_midnight && dt.hour() == 0 && dt.minute() == 0;
                    let label = if is_midnight {
                        dt.format("%m-%d").to_string()
                    } else {
                        dt.format(time_fmt).to_string()
                    };
                    ticks.push(TimeTick {
                        at,
                        label: label.into(),
                        emphasized: is_midnight,
                    });
                }
                at += step_secs;
            }
        }
    }
    if ticks.len() >= 2 {
        return ticks.into();
    }
    // Fallback for narrow custom ranges that do not straddle two aligned marks.
    let (format, divisions) = match span {
        0..=599 => ("%H:%M:%S", 6),
        600..=86_399 => ("%H:%M", 6),
        86_400..=259_199 => ("%m-%d %H:%M", 6),
        _ => ("%m-%d", (span / 86_400).clamp(2, 7)),
    };
    (0..=divisions)
        .map(|i| {
            let at = start + span * i / divisions;
            TimeTick {
                at,
                label: format_local_datetime(at, format).into(),
                emphasized: false,
            }
        })
        .collect()
}

// Retain each tab's provider index for its focus handle. The order inside
// each group stays the same as the Providers settings.
pub(super) fn ordered_quota_tabs(
    has_observations: &HashMap<ProviderKind, bool>,
) -> impl Iterator<Item = (usize, ProviderKind)> + '_ {
    let all = ProviderKind::ALL.into_iter().enumerate();
    all.clone()
        .filter(|(_, p)| has_observations.get(p) == Some(&true))
        .chain(all.filter(|(_, p)| has_observations.get(p) != Some(&true)))
}

pub(super) fn quota_tab_target(
    tabs: &[(usize, ProviderKind)],
    current: ProviderKind,
    key: &str,
) -> Option<(usize, ProviderKind)> {
    let index = tabs.iter().position(|(_, p)| *p == current)?;
    let count = tabs.len();
    let next = match key {
        "left" => (index + count - 1) % count,
        "right" => (index + 1) % count,
        "home" => 0,
        "end" => count - 1,
        // Kit Button handles Enter and Space through the click callback.
        _ => return None,
    };
    Some(tabs[next])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::{PlanBalance, PlanUsage, PlanWindow};

    #[test]
    fn quota_reset_summary_shows_both_clock_time_and_remaining_duration() {
        let now = 1_797_580_800; // 2026-12-18 16:00:00 +08:00
        let short = quota_reset_summary(now + 71 * 60, now);
        assert!(short.contains(':'));
        assert!(short.contains('·'));
        let long = quota_reset_summary(now + (2 * 24 + 7) * 3600, now);
        assert!(long.contains(':'));
        assert!(long.contains('·'));
    }

    #[test]
    fn quota_tabs_prioritize_observations_without_changing_focus_ids() {
        use ProviderKind::{Amp, Claude, Codex, Grok, Pi};
        let order: Vec<_> = ordered_quota_tabs(&HashMap::from([
            (Pi, true),
            (Grok, true),
            (Codex, true),
            (Claude, false),
        ]))
        .filter(|(_, p)| [Amp, Claude, Codex, Grok].contains(p))
        .collect();
        assert_eq!(order, [(3, Codex), (8, Grok), (0, Amp), (2, Claude)]);
        assert_eq!(quota_tab_target(&order, Amp, "home"), Some((3, Codex)));
        assert_eq!(quota_tab_target(&order, Grok, "right"), Some((0, Amp)));
        assert_eq!(ordered_quota_tabs(&HashMap::new()).next(), Some((0, Amp)));
    }

    #[test]
    fn quota_keyboard_navigation_only_visits_visible_providers() {
        use ProviderKind::{Claude, Codex, Grok};
        let tabs = [(2, Claude), (8, Grok)];
        assert_eq!(quota_tab_target(&tabs, Claude, "right"), Some((8, Grok)));
        assert_eq!(quota_tab_target(&tabs, Claude, "left"), Some((8, Grok)));
        assert_eq!(quota_tab_target(&tabs, Grok, "right"), Some((2, Claude)));
        assert_eq!(quota_tab_target(&tabs, Grok, "home"), Some((2, Claude)));
        assert_eq!(quota_tab_target(&tabs, Claude, "end"), Some((8, Grok)));
        assert_eq!(quota_tab_target(&tabs, Codex, "enter"), None);
        assert_eq!(quota_tab_target(&tabs, Claude, "enter"), None);
        assert_eq!(quota_tab_target(&tabs, Grok, "space"), None);
        assert_eq!(quota_tab_target(&[], Grok, "right"), None);
    }

    #[test]
    fn reset_details_use_the_last_successful_sample_in_range_and_never_form_a_series() {
        let snapshot = |at, count| QuotaSample {
            at,
            usage: Some(PlanUsage {
                plan_label: None,
                windows: vec![],
                balances: vec![],
                banked_resets: vec![crate::usage::BankedResets {
                    source: "Codex".into(),
                    count,
                    usable_now: Some(0),
                    grants: Vec::new(),
                }],
            }),
        };
        let samples = [
            snapshot(1, 1),
            snapshot(60, 2),
            QuotaSample {
                at: 90,
                usage: None,
            },
            snapshot(120, 3),
        ];
        let view = QuotaRange::Custom {
            start: 30,
            end: 100,
        }
        .prepare(&samples, Duration::from_secs(60), 150);
        let (at, resets) = view.resets.unwrap();
        assert_eq!((at, resets[0].count), (60, 2));
        assert!(view.history.axes.is_empty() && view.history.observations.is_empty());
    }

    #[test]
    fn selected_range_uses_wall_time_and_surfaces_pre_window_anchor() {
        let now = 1_000_000;
        let start = now - 3600;
        let sample = |at, balance: Option<f64>| QuotaSample {
            at,
            usage: balance.map(|remaining| PlanUsage {
                banked_resets: Vec::new(),
                plan_label: None,
                windows: vec![],
                balances: vec![PlanBalance {
                    label: "Credit".into(),
                    currency: "USD".into(),
                    remaining,
                }],
            }),
        };
        let samples = [
            sample(now - 8 * 86400, Some(5000.)),
            sample(start - 1, Some(4000.)),
            sample(start, Some(8.)),
            sample(start + 300, None),
            sample(start + 600, Some(3.)),
            sample(now, Some(0.)),
            sample(now + 1, Some(999.)),
        ];
        let cadence = Duration::from_secs(300);
        let view = QuotaRange::Hours(1).prepare(&samples, cadence, now);
        assert_eq!((view.start, view.end), (start, now));
        assert_eq!(
            view.history
                .observations
                .iter()
                .map(|s| s.at)
                .collect::<Vec<_>>(),
            [start, start + 600, now]
        );
        assert_eq!(view.history.axes[0].max, 8.);
        assert!(view.history.series[0].points[1].gap);
        assert_eq!(view.history.series[0].points.last().unwrap().value, 0.);
        assert_eq!(view.anchor.as_ref().unwrap().at, start - 1);

        for (range, hours) in [
            (QuotaRange::Hours(6), 6),
            (QuotaRange::Hours(24), 24),
            (QuotaRange::Week, 168),
        ] {
            let view = range.prepare(&samples[..1], cadence, now);
            assert_eq!((view.start, view.end), (now - hours * 3600, now));
            assert!(view.history.observations.is_empty());
            // The retained 8-day-old anchor is surfaced instead of an empty state.
            assert_eq!(view.anchor.as_ref().unwrap().at, now - 8 * 86400);
        }
        let custom = QuotaRange::Custom {
            start: start + 300,
            end: start + 600,
        };
        let view = custom.prepare(&samples, cadence, now);
        assert_eq!((view.start, view.end), (start + 300, start + 600));
        assert_eq!(view.history.observations.len(), 1);
        assert_eq!(view.history.observations[0].at, start + 600);
        assert!(parse_custom_range("2026-12-01", "2026-12-01").is_some());
        assert!(parse_custom_range("2026-12-02 13:01", "2026-12-02 13:00").is_none());
        assert!(parse_custom_range("2026-02-30", "2026-03-01").is_none());
    }

    #[test]
    fn history_preserves_wall_time_and_marks_only_missing_observations() {
        let sample = |at, percent: Option<f64>| QuotaSample {
            at,
            usage: percent.map(|percent| PlanUsage {
                banked_resets: Vec::new(),
                plan_label: None,
                balances: vec![],
                windows: vec![PlanWindow {
                    id: "weekly".into(),
                    label: "Weekly".into(),
                    label_kind: None,
                    percent,
                    resets_at: None,
                }],
            }),
        };
        let h = prepare_history(
            &[
                sample(10, Some(0.)),
                sample(340, Some(10.)),
                sample(550, None),
                sample(620, Some(20.)),
                sample(5000, Some(0.)),
            ],
            Duration::from_secs(300),
        );
        assert_eq!(
            h.series[0]
                .points
                .iter()
                .map(|p| (p.at, p.value, p.gap))
                .collect::<Vec<_>>(),
            vec![
                (10, 100., false),
                (340, 90., false),
                (620, 80., true),
                (5000, 100., true)
            ]
        );
    }

    #[test]
    fn mixed_quota_series_share_time_and_scale_only_with_like_units() {
        let balance = |label: &str, currency: &str, remaining| PlanBalance {
            label: label.into(),
            currency: currency.into(),
            remaining,
        };
        let history = prepare_history(
            &[
                QuotaSample {
                    at: 10,
                    usage: Some(PlanUsage {
                        banked_resets: Vec::new(),
                        plan_label: None,
                        windows: vec![],
                        balances: vec![
                            balance("Credit", "USD", 2500.),
                            balance("Credit", "EUR", 0.),
                        ],
                    }),
                },
                QuotaSample {
                    at: 310,
                    usage: Some(PlanUsage {
                        banked_resets: Vec::new(),
                        plan_label: None,
                        windows: vec![PlanWindow {
                            id: "daily".into(),
                            label: "Daily".into(),
                            label_kind: None,
                            percent: 25.,
                            resets_at: None,
                        }],
                        balances: vec![
                            balance("Credit", "USD", 1250.),
                            balance("Rewards", "USD", -100.),
                        ],
                    }),
                },
            ],
            Duration::from_secs(300),
        );
        assert_eq!(
            history
                .observations
                .iter()
                .map(|s| s.at)
                .collect::<Vec<_>>(),
            [10, 310]
        );
        assert_eq!(history.series.len(), 4);
        assert_eq!(history.axes.len(), 3);
        let percent = &history.axes[0];
        assert_eq!(percent.currency, None);
        assert_eq!(percent.height_fraction(75.), 0.75);
        let usd: Vec<_> = history
            .series
            .iter()
            .filter(|s| s.currency.as_deref() == Some("USD"))
            .collect();
        assert_eq!(usd[0].axis, usd[1].axis);
        let dollars = &history.axes[usd[0].axis];
        assert!(dollars.min <= -100. && dollars.max >= 2500.);
        assert!(dollars.ticks.len() >= 4);
        let euros = history
            .axes
            .iter()
            .find(|a| a.currency.as_deref() == Some("EUR"))
            .unwrap();
        assert_eq!(euros.height_fraction(0.), 0.);
        assert_ne!(
            euros.format_tick(euros.ticks[0]),
            euros.format_tick(euros.ticks[1])
        );
    }
}
