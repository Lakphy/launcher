use std::time::Duration;

use gpui::{
    AnyElement, Div, IntoElement, ParentElement, Pixels, Styled, div, pulsating_between, px,
};

use crate::theme::Theme;

use super::{motion, tokens};

const SKELETON_PULSE_MS: u64 = 1400;
const SKELETON_MIN_OPACITY: f32 = 0.45;
const SKELETON_MAX_OPACITY: f32 = 0.90;

/// A single horizontal skeleton line placeholder.
///
/// Uses `tokens::radius::xs()` for body/caption lines and `tokens::radius::sm()`
/// for taller display/metric blocks so every loading placeholder follows the
/// app's corner-radius ladder.
pub fn line(width: f32, height: f32, theme: &Theme) -> Div {
    let radius = if height >= 18.0 {
        tokens::radius::sm()
    } else {
        tokens::radius::xs()
    };
    div()
        .h(px(height))
        .w(px(width))
        .flex_none()
        .rounded(radius)
        .bg(theme.overlay_strong)
}

/// Full-width horizontal skeleton line placeholder.
pub fn line_full(height: f32, theme: &Theme) -> Div {
    let radius = if height >= 18.0 {
        tokens::radius::sm()
    } else {
        tokens::radius::xs()
    };
    div()
        .h(px(height))
        .w_full()
        .flex_none()
        .rounded(radius)
        .bg(theme.overlay_strong)
}

/// Rectangular skeleton block for charts, cards, or media placeholders.
pub fn block(height: f32, radius: Pixels, theme: &Theme) -> Div {
    div()
        .h(px(height))
        .w_full()
        .rounded(radius)
        .bg(theme.overlay)
}

/// Thin full-width progress/meter bar placeholder.
pub fn track(theme: &Theme) -> Div {
    div()
        .h(px(4.0))
        .w_full()
        .flex_none()
        .rounded_full()
        .bg(theme.overlay_strong)
}

/// Wrap any skeleton silhouette in the shared low-cadence breathing pulse.
///
/// Rides [`motion::pulse`] at half stride (~15 Hz) and automatically freezes
/// cleanly under macOS Reduce Motion without scheduling frames.
pub fn pulse(body: impl IntoElement + 'static) -> AnyElement {
    let body = body.into_any_element();
    motion::pulse(Duration::from_millis(SKELETON_PULSE_MS), move |phase| {
        div()
            .child(body)
            .opacity(pulsating_between(
                SKELETON_MIN_OPACITY,
                SKELETON_MAX_OPACITY,
            )(phase))
            .into_any_element()
    })
    .every(2)
    .into_any_element()
}
