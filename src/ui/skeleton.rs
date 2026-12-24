use gpui::{AnyElement, IntoElement, Pixels, Styled, px};
use gpui_component::skeleton::Skeleton;

use crate::theme::Theme;

use super::tokens;

/// A single horizontal skeleton line placeholder backed by `gpui-component`'s
/// [`Skeleton`].
///
/// Uses `tokens::radius::xs()` for body/caption lines and `tokens::radius::sm()`
/// for taller display/metric blocks so every loading placeholder follows the
/// app's corner-radius ladder.
pub fn line(width: f32, height: f32, theme: &Theme) -> Skeleton {
    let radius = if height >= 18.0 {
        tokens::radius::sm()
    } else {
        tokens::radius::xs()
    };
    Skeleton::new()
        .h(px(height))
        .w(px(width))
        .flex_none()
        .rounded(radius)
        .bg(theme.overlay_strong)
}

/// Full-width horizontal skeleton line placeholder.
pub fn line_full(height: f32, theme: &Theme) -> Skeleton {
    let radius = if height >= 18.0 {
        tokens::radius::sm()
    } else {
        tokens::radius::xs()
    };
    Skeleton::new()
        .h(px(height))
        .w_full()
        .flex_none()
        .rounded(radius)
        .bg(theme.overlay_strong)
}

/// Rectangular skeleton block for charts, cards, or media placeholders.
pub fn block(height: f32, radius: Pixels, theme: &Theme) -> Skeleton {
    Skeleton::new()
        .h(px(height))
        .w_full()
        .rounded(radius)
        .bg(theme.overlay)
}

/// Thin full-width progress/meter bar placeholder.
pub fn track(theme: &Theme) -> Skeleton {
    Skeleton::new()
        .h(px(4.0))
        .w_full()
        .flex_none()
        .rounded_full()
        .bg(theme.overlay_strong)
}

/// Container wrapper for a skeleton silhouette.
///
/// Each [`Skeleton`] element from `gpui-component` drives its own breathing
/// animation and honors `reduce_motion`, so this passes the composed silhouette
/// straight through without double-animating.
pub fn pulse(body: impl IntoElement + 'static) -> AnyElement {
    body.into_any_element()
}
