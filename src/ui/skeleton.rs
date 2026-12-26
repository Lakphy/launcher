use std::time::Duration;

use gpui::{AnyElement, Div, IntoElement, Pixels, Styled, bounce, div, ease_in_out, px};

use crate::theme::Theme;

use super::{motion, tokens};

/// A static line in a shared skeleton animation.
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

/// Kit 1.1 animates every Skeleton independently at display rate. Keep
/// the same two-second breathing curve, but lease only one 15 Hz pulse
/// for the silhouette and leave its original flex geometry untouched.
pub fn pulse(body: Div) -> AnyElement {
    motion::pulse(Duration::from_secs(2), move |phase| {
        body.opacity(1.0 - 0.5 * bounce(ease_in_out)(phase))
            .into_any_element()
    })
    .every(2)
    .into_any_element()
}
