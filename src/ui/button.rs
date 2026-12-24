use gpui::{Div, ElementId, FontWeight, InteractiveElement, Stateful, Styled, div, prelude::*, px};

use crate::theme::Theme;

use super::tokens;

/// Visual prominence level for a standard clickable button.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonVariant {
    /// High-emphasis primary action button (inverse surface, jitter-free focus).
    Primary,
    /// Standard bordered macOS secondary push button.
    Secondary,
    /// Borderless quiet action button that reveals a surface wash on hover.
    Ghost,
    /// Bordered destructive button (turns danger on hover).
    Destructive,
}

/// Standard button heights aligned to [`tokens::size`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonSize {
    /// 24 pt compact button for dense inline strips (queued messages, inline tools).
    Sm,
    /// 28 pt default macOS control height.
    Md,
}

/// Build a unified clickable button with macOS-consistent height, corner radius,
/// pointer cursor, jitter-free focus ring, hover wash, and `overlay_strong` press state.
pub fn button(
    id: impl Into<ElementId>,
    variant: ButtonVariant,
    size: ButtonSize,
    disabled: bool,
    theme: &Theme,
) -> Stateful<Div> {
    let (height, pad_x, text_size, line_height) = match size {
        ButtonSize::Sm => (
            tokens::size::control_sm(),
            tokens::space::sm(),
            tokens::font::subhead(),
            tokens::font::subhead_line(),
        ),
        ButtonSize::Md => (
            tokens::size::control_md(),
            px(10.0),
            tokens::font::body(),
            tokens::font::body_line(),
        ),
    };

    let (border_color, bg_color, text_color) = match variant {
        ButtonVariant::Primary => (
            gpui::transparent_black(),
            Some(theme.inverse),
            theme.on_inverse,
        ),
        ButtonVariant::Secondary => (theme.border_strong, Some(theme.surface), theme.text),
        ButtonVariant::Ghost => (gpui::transparent_black(), None, theme.text_secondary),
        ButtonVariant::Destructive => (
            theme.border_strong,
            Some(theme.surface),
            theme.text_secondary,
        ),
    };

    div()
        .id(id)
        .tab_index(0)
        .h(height)
        .px(pad_x)
        .flex_none()
        .rounded(tokens::radius::sm())
        .border_1()
        .border_color(border_color)
        .when_some(bg_color, |element, bg| element.bg(bg))
        .flex()
        .items_center()
        .justify_center()
        .gap(px(6.0))
        .text_size(text_size)
        .line_height(line_height)
        .font_weight(match variant {
            ButtonVariant::Ghost => FontWeight::NORMAL,
            ButtonVariant::Primary => FontWeight::SEMIBOLD,
            ButtonVariant::Secondary | ButtonVariant::Destructive => FontWeight::MEDIUM,
        })
        .text_color(text_color)
        .focus_visible(|style| style.border_color(theme.accent))
        .when(disabled, |element| element.cursor_default().opacity(0.55))
        .when(!disabled, |element| {
            let element = element.cursor_pointer();
            match variant {
                ButtonVariant::Primary => element
                    .hover(|style| style.opacity(0.9))
                    .active(|style| style.opacity(0.8)),
                ButtonVariant::Secondary => element
                    .hover(|style| style.bg(theme.overlay))
                    .active(|style| style.bg(theme.overlay_strong)),
                ButtonVariant::Ghost => element
                    .hover(|style| style.bg(theme.overlay).text_color(theme.text))
                    .active(|style| style.bg(theme.overlay_strong)),
                ButtonVariant::Destructive => element
                    .hover(|style| {
                        style
                            .bg(theme.danger_soft)
                            .border_color(theme.danger_border())
                            .text_color(theme.danger)
                    })
                    .active(|style| {
                        style
                            .bg(theme.danger_soft)
                            .border_color(theme.danger_border())
                            .text_color(theme.danger)
                            .opacity(0.85)
                    }),
            }
        })
}

/// Square bordered icon button matching [`ButtonSize::Md`] (`28 × 28 pt`) or
/// [`ButtonSize::Sm`] (`24 × 24 pt`).
pub fn outlined_icon_button(
    id: impl Into<ElementId>,
    size: ButtonSize,
    disabled: bool,
    theme: &Theme,
) -> Stateful<Div> {
    let dim = match size {
        ButtonSize::Sm => tokens::size::control_sm(),
        ButtonSize::Md => tokens::size::control_md(),
    };
    div()
        .id(id)
        .tab_index(0)
        .size(dim)
        .flex_none()
        .rounded(tokens::radius::sm())
        .border_1()
        .border_color(theme.border_strong)
        .bg(theme.surface)
        .flex()
        .items_center()
        .justify_center()
        .focus_visible(|style| style.border_color(theme.accent))
        .when(disabled, |element| element.cursor_default().opacity(0.55))
        .when(!disabled, |element| {
            element
                .cursor_pointer()
                .hover(|style| style.bg(theme.overlay))
                .active(|style| style.bg(theme.overlay_strong))
        })
}
