//! Shared pulse clock for the repeating loaders.
//!
//! A repeating `with_animation` element requests a redraw every display frame
//! for as long as it is mounted — one working row pinned the whole window at
//! 120 Hz on a ProMotion panel. Loaders instead read their phase from one
//! shared clock: it ticks at up to 60 fps, notifies only views that painted a
//! loader recently, and parks itself once the last lease lapses, so a window
//! with no loader mounted schedules nothing at all. Every loader shares one
//! epoch, keeping multi-instance loaders phase-locked.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App, EntityId, Global, IntoElement, RenderOnce, Svg, Transformation, Window,
    ease_out_quint, percentage,
};

/// Repeat-tick interval, rounded up so spinner ticks never exceed 60 fps.
const PULSE_TICK: Duration = Duration::from_nanos(16_666_667);

/// Non-spinning pulses retain their ~30 fps cadence on the faster clock.
const PULSE_STRIDE: u32 = 2;

/// How long a view stays on the tick list after it last painted a loader. One
/// lease outlives a few missed frames; an unmounted loader stops renewing and
/// its view drops off, letting the clock park.
const PULSE_LEASE: Duration = Duration::from_millis(300);

/// One cycle of the slowest task indicator (the unread dot). The elapsed
/// label has its own one-second wake even while a tool stays silent.
const TASK_PULSE_GRACE: Duration = Duration::from_millis(2400);

/// The rotating `loader-circle` spinners' period.
const SPINNER_PERIOD: Duration = Duration::from_millis(900);

struct Lease {
    until: Instant,
    /// Notify this view every `stride`-th tick. A view's whole subtree
    /// rebuilds per notify, so a loader on an expensive surface can trade
    /// animation granularity for a cheaper cadence.
    stride: u32,
}

struct PulseClock {
    epoch: Instant,
    task_motion_until: Option<Instant>,
    leases: HashMap<EntityId, Lease>,
    ticks: u64,
    running: bool,
}

impl Global for PulseClock {}

impl Default for PulseClock {
    fn default() -> Self {
        Self {
            epoch: Instant::now(),
            task_motion_until: None,
            leases: HashMap::new(),
            ticks: 0,
            running: false,
        }
    }
}

impl PulseClock {
    fn note_task_progress(&mut self, now: Instant) {
        self.task_motion_until = Some(now + TASK_PULSE_GRACE);
    }

    fn animate(&self, pulse: &Pulse, active: bool, reduce_motion: bool, now: Instant) -> bool {
        active
            && !reduce_motion
            && (!pulse.task || self.task_motion_until.is_some_and(|until| now < until))
    }

    fn lease(&mut self, view: EntityId, stride: u32, now: Instant) {
        let until = now + PULSE_LEASE;
        // A view hosting both a full-rate and a strided loader keeps full rate.
        self.leases
            .entry(view)
            .and_modify(|lease| {
                lease.until = until;
                lease.stride = lease.stride.min(stride);
            })
            .or_insert(Lease { until, stride });
    }

    fn tick(&mut self, now: Instant) -> Vec<EntityId> {
        self.ticks += 1;
        self.leases.retain(|_, lease| lease.until > now);
        self.leases
            .iter_mut()
            .filter(|(_, lease)| self.ticks % lease.stride.max(1) as u64 == 0)
            .map(|(view, lease)| {
                // Re-establish the stride on the next paint. An unpainted
                // view (e.g. an occluded window) gets no repeat wakeups.
                lease.stride = u32::MAX;
                *view
            })
            .collect()
    }
}

/// The submission or driver update already notifies the view. Do not start
/// the clock here: only an indicator that actually paints needs it.
pub fn note_task_progress(cx: &mut App) {
    cx.default_global::<PulseClock>()
        .note_task_progress(Instant::now());
}

/// Keep `view` re-rendering at ~30 fps until the lease lapses. A caller
/// that stops leasing stops being notified, and the clock parks once no
/// leases remain — quiescence needs no unsubscribe step.
pub fn pulse_lease(view: EntityId, cx: &mut App) {
    pulse_lease_with_stride(view, PULSE_STRIDE, cx);
}

/// [`pulse_lease`] at half rate (~15 fps), for animations whose view
/// is expensive to rebuild and whose motion survives the coarser step — a
/// notify re-renders the view's whole subtree, so cadence is priced per
/// tick, not per animation.
pub fn pulse_lease_slow(view: EntityId, cx: &mut App) {
    pulse_lease_with_stride(view, PULSE_STRIDE * 2, cx);
}

fn pulse_lease_with_stride(view: EntityId, stride: u32, cx: &mut App) {
    let clock = cx.default_global::<PulseClock>();
    clock.lease(view, stride, Instant::now());
    if clock.running {
        return;
    }
    clock.running = true;
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor().timer(PULSE_TICK).await;
            let parked = cx.update(|cx| {
                let clock = cx.default_global::<PulseClock>();
                let due = clock.tick(Instant::now());
                if clock.leases.is_empty() {
                    clock.running = false;
                    return true;
                }
                if !due.is_empty() {
                    launcher_diagnostics::pulse_wake();
                }
                for view in due {
                    cx.notify(view);
                }
                false
            });
            if parked {
                break;
            }
        }
    })
    .detach();
}

/// Phase in `[0,1)` plus a lease for the owning view. Paused loaders hold
/// the cycle's first frame, matching the system reduce-motion behavior.
fn pulse_phase(pulse: &Pulse, window: &Window, cx: &mut App) -> f32 {
    let reduce_motion = cx.reduce_motion();
    let clock = cx.default_global::<PulseClock>();
    let now = Instant::now();
    // GPUI refreshes the window on activation. Inactive but still visible
    // windows keep their static indicators and the normal content updates.
    if !clock.animate(pulse, window.is_window_active(), reduce_motion, now) {
        return 0.0;
    }
    let phase = ((now - clock.epoch).as_secs_f32() / pulse.period.as_secs_f32()).fract();
    pulse_lease_with_stride(window.current_view(), pulse.stride, cx);
    phase
}

/// A loader element styled from the shared clock's phase. Resolving the phase
/// is deferred to render, where the owning view is known, so call sites need
/// neither a `Window` nor an `EntityId` in scope.
pub fn pulse(period: Duration, render: impl FnOnce(f32) -> AnyElement + 'static) -> Pulse {
    Pulse {
        period,
        stride: PULSE_STRIDE,
        task: false,
        render: Box::new(render),
    }
}

/// A rotating loader icon riding the shared clock at up to 60 fps.
pub fn spin(icon: Svg) -> AnyElement {
    let mut pulse = spinner(icon);
    pulse.stride = 1;
    pulse.into_any_element()
}

/// A session or background-work spinner that rests between task updates.
pub fn spin_task(icon: Svg) -> AnyElement {
    spinner(icon).task_indicator().into_any_element()
}

fn spinner(icon: Svg) -> Pulse {
    pulse(SPINNER_PERIOD, move |phase| {
        icon.with_transformation(Transformation::rotate(percentage(phase)))
            .into_any_element()
    })
}

#[derive(IntoElement)]
pub struct Pulse {
    period: Duration,
    stride: u32,
    task: bool,
    render: Box<dyn FnOnce(f32) -> AnyElement>,
}

impl Pulse {
    /// Keep the indicator visible, but only animate it briefly after task
    /// progress. Repaints from timers and input never extend this interval.
    pub fn task_indicator(mut self) -> Self {
        self.task = true;
        self
    }

    /// Tick every `stride`-th ~30 fps pulse instead of every one. A view's whole
    /// subtree rebuilds per notify — the pane ticks at the fastest of its
    /// lessees — so a loader mounted for a whole turn on an expensive
    /// surface should ride the coarser cadence.
    pub fn every(mut self, stride: u32) -> Self {
        self.stride = stride.max(1).saturating_mul(PULSE_STRIDE);
        self
    }
}

impl RenderOnce for Pulse {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let phase = pulse_phase(&self, window, cx);
        (self.render)(phase)
    }
}

/// Display a Kit progress meter at its source cadence (stream or pulse).
/// Pass the same value as the meter's `value` property. Kit 1.1 starts a
/// display-rate transition for each change and has no per-meter opt-out.
pub fn meter_reading(value: f32, meter: impl RenderOnce) -> AnyElement {
    MeterReading { value, meter }.into_any_element()
}

// Scope only the transition lookup to this reading. Kit keys each meter
// independently by its own ID. The returned element is laid out in the
// original namespace, keeping the AccessKit node ID stable.
#[derive(IntoElement)]
struct MeterReading<T: RenderOnce> {
    value: f32,
    meter: T,
}

impl<T: RenderOnce> RenderOnce for MeterReading<T> {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        window.with_element_namespace(("meter-reading", self.value.to_bits() as usize), |window| {
            self.meter.render(window, cx).into_any_element()
        })
    }
}

/// How long a side panel takes to slide open or shut. 200ms is long enough to
/// read as travel rather than a jump cut, short enough that the layout is
/// settled before the pointer arrives anywhere else.
pub const PANEL_SLIDE: Duration = Duration::from_millis(200);

/// A one-shot width slide, evaluated from `render` instead of wrapped around
/// an element.
///
/// `with_animation` cannot drive this. The width feeds the flex layout of the
/// panel's *siblings* — the transcript column takes whatever the panels leave
/// — and gpui keys an animation element by its element-id path, so a wrapper
/// that remounts would replay the slide from zero. Evaluating by hand keeps
/// the element tree's shape constant: a finished or dropped tween is exactly
/// the steady state.
#[derive(Clone, Copy, Debug)]
pub struct WidthTween {
    from: f32,
    started: Instant,
}

impl WidthTween {
    /// Start a slide from the width the panel currently occupies, so a toggle
    /// mid-slide reverses from where the edge actually is instead of jumping
    /// back to the far end.
    pub fn new(from: f32) -> Self {
        Self {
            from,
            started: Instant::now(),
        }
    }

    /// Eased width on the way to `target`, or `None` once the slide is over —
    /// the caller then drops the tween and reads `target` directly, which is
    /// also what retires a closed panel from the element tree.
    pub fn width_toward(&self, target: f32) -> Option<f32> {
        width_at(self.from, target, self.started.elapsed())
    }
}

fn width_at(from: f32, target: f32, elapsed: Duration) -> Option<f32> {
    let progress = elapsed.as_secs_f32() / PANEL_SLIDE.as_secs_f32();
    (progress < 1.0).then(|| from + (target - from) * ease_out_quint()(progress.max(0.0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn ten_placeholders_and_a_spinner_do_not_enqueue_per_frame_callbacks(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{Context, Render, div, prelude::*};
        struct Loading;
        impl Render for Loading {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let theme = crate::theme::Theme::current(cx);
                div()
                    .child(crate::ui::spinner(12., theme.text))
                    .child(crate::ui::skeleton::pulse(
                        div().flex().flex_col().children(
                            (0..10).map(|_| crate::ui::skeleton::line(100., 12., &theme)),
                        ),
                    ))
            }
        }
        cx.update(gpui_component::init);
        for reduce_motion in [true, false] {
            cx.update(|cx| cx.set_reduce_motion(reduce_motion));
            let (_view, window) = cx.add_window_view(|_, _| Loading);
            window.run_until_parked();
            for _ in 0..4 {
                window.update(|window, cx| {
                    assert_eq!(window.simulate_next_frame(cx), 0);
                    let active = window.is_window_active() && !reduce_motion;
                    assert_eq!(
                        cx.default_global::<PulseClock>().leases.len(),
                        usize::from(active)
                    );
                });
                window.run_until_parked();
            }
        }
    }

    #[test]
    fn a_silent_tool_wait_parks_task_indicators_until_new_progress() {
        // Replay the 150 s interval from #7 at a perfect 60 Hz. The working
        // spinner and unread dot share one sidebar, the dots another pane.
        let replay = |task: bool| {
            let mut clock = PulseClock::default();
            let start = clock.epoch;
            clock.note_task_progress(start);
            let sidebar = EntityId::from(1);
            let transcript = EntityId::from(2);
            let indicators = [
                (sidebar, spinner(gpui::svg())),
                (
                    sidebar,
                    pulse(TASK_PULSE_GRACE, |_| unreachable!()).every(3),
                ),
                (
                    transcript,
                    pulse(Duration::from_millis(1400), |_| unreachable!()).every(2),
                ),
            ]
            .map(|(view, pulse)| (view, if task { pulse.task_indicator() } else { pulse }));
            let mut wakes = 0;
            for frame in 0..=9000 {
                let now = start + PULSE_TICK * frame;
                let due = if clock.leases.is_empty() {
                    Vec::new()
                } else {
                    clock.tick(now)
                };
                wakes += usize::from(!due.is_empty());
                for (view, pulse) in &indicators {
                    // Repaint time labels independently every second.
                    if (frame % 60 == 0 || due.contains(view))
                        && clock.animate(pulse, true, false, now)
                    {
                        clock.lease(*view, pulse.stride, now);
                    }
                }
            }
            if task {
                assert!(clock.leases.is_empty());
                let resumed = start + Duration::from_secs(150);
                clock.note_task_progress(resumed);
                assert!(clock.animate(&indicators[0].1, true, false, resumed));
            }
            wakes
        };
        assert_eq!(replay(false), 4500);
        assert_eq!(replay(true), 72);
    }

    #[test]
    fn inactive_and_reduced_motion_windows_do_not_renew_repeating_loaders() {
        let mut clock = PulseClock::default();
        let now = clock.epoch;
        let loader = spinner(gpui::svg());
        let task = spinner(gpui::svg()).task_indicator();
        assert!(clock.animate(&loader, true, false, now));
        assert!(!clock.animate(&task, true, false, now));
        clock.note_task_progress(now);
        for pulse in [&loader, &task] {
            assert!(!clock.animate(pulse, false, false, now));
            assert!(!clock.animate(pulse, true, true, now));
            assert!(clock.animate(pulse, true, false, now));
        }
        // An occluded window stops receiving display-link paints. A lease
        // already issued when visible may wake once, then must expire.
        let view = EntityId::from(1);
        clock.lease(view, 1, now);
        assert_eq!(clock.tick(now + PULSE_TICK), vec![view]);
        assert!(clock.tick(now + PULSE_TICK * 2).is_empty());
        assert!(clock.tick(now + PULSE_LEASE).is_empty());
        assert!(clock.leases.is_empty());
    }

    #[test]
    fn a_slide_eases_out_and_then_retires() {
        let start = width_at(0.0, 260.0, Duration::ZERO).expect("a fresh slide is in flight");
        assert!(start.abs() < 0.01, "the slide opens from its start width");

        let half = width_at(0.0, 260.0, PANEL_SLIDE / 2).expect("halfway is in flight");
        assert!(
            half > 130.0,
            "ease-out covers most of the distance early, got {half}"
        );

        assert_eq!(
            width_at(0.0, 260.0, PANEL_SLIDE),
            None,
            "an elapsed slide reports no width so the caller settles on the target"
        );
    }

    #[test]
    fn a_slide_reversed_mid_flight_leaves_from_where_it_is() {
        let interrupted = width_at(0.0, 260.0, PANEL_SLIDE / 4).expect("in flight");
        let reversed = width_at(interrupted, 0.0, Duration::ZERO).expect("in flight");
        assert!(
            (reversed - interrupted).abs() < 0.01,
            "the reversed slide starts at the interrupted width"
        );
    }
}
