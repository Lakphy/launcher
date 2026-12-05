use gpui::{Div, ElementId, FontWeight, InteractiveElement, Stateful, Styled, div, prelude::*, px};

use crate::theme::Theme;

use super::tokens;

/// Outer container for a macOS-style segmented control.
pub fn group(theme: &Theme) -> Div {
    div()
        .rounded(tokens::radius::sm())
        .border_1()
        .border_color(theme.border_strong)
        .bg(theme.surface)
        .flex()
        .overflow_hidden()
}

/// One segment inside [`group`].
///
/// End segments receive concentric inner corner radii so hover/selection fills
/// align cleanly with the outer 1 px border, and every segment keeps a
/// transparent baseline border so `focus_visible` never causes 1 px jitter.
pub fn item(
    id: impl Into<ElementId>,
    index: usize,
    count: usize,
    selected: bool,
    compact: bool,
    theme: &Theme,
) -> Stateful<Div> {
    let inner_radius = px(tokens::radius::concentric(tokens::radius::SM, 1.0));
    let height = if compact {
        tokens::size::control_sm()
    } else {
        tokens::size::control_md()
    };
    let pad_x = if compact { px(9.0) } else { px(11.0) };

    div()
        .id(id)
        .tab_index(0)
        .when(index == 0, |element| element.rounded_l(inner_radius))
        .when(index + 1 == count, |element| {
            element.rounded_r(inner_radius)
        })
        .border_1()
        .border_color(gpui::transparent_black())
        .focus_visible(|style| style.border_color(theme.accent))
        .h(height)
        .px(pad_x)
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_size(tokens::font::subhead())
        .line_height(tokens::font::subhead_line())
        .when(selected, |element| element.font_weight(FontWeight::MEDIUM))
        .text_color(if selected {
            theme.text
        } else {
            theme.text_secondary
        })
        .when(selected, |element| element.bg(theme.overlay_strong))
        .when(!selected, |element| {
            element
                .hover(|style| style.bg(theme.overlay).text_color(theme.text))
                .active(|style| style.bg(theme.overlay_strong))
        })
}
