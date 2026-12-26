use gpui::{ElementId, FontWeight, Styled, px};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{Disableable as _, Sizable as _};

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
    /// Bordered destructive button.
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

/// Build a unified clickable button backed by `gpui_component::button::Button`,
/// preserving Launcher's macOS height ladder, corner radius, typography weight,
/// keyboard Enter/Space activation, focus ring, and AccessKit `Role::Button`.
pub fn button(
    id: impl Into<ElementId>,
    variant: ButtonVariant,
    size: ButtonSize,
    disabled: bool,
    _theme: &Theme,
) -> Button {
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

    let base = Button::new(id)
        .rounded(tokens::radius::sm())
        .disabled(disabled);
    let base = match size {
        ButtonSize::Sm => base.small(),
        ButtonSize::Md => base,
    };
    let base = match variant {
        ButtonVariant::Primary => base.primary(),
        ButtonVariant::Secondary => base,
        ButtonVariant::Ghost => base.ghost(),
        ButtonVariant::Destructive => base.danger().outline(),
    };

    base.h(height)
        .px(pad_x)
        .text_size(text_size)
        .line_height(line_height)
        .font_weight(match variant {
            ButtonVariant::Ghost => FontWeight::NORMAL,
            ButtonVariant::Primary => FontWeight::SEMIBOLD,
            ButtonVariant::Secondary | ButtonVariant::Destructive => FontWeight::MEDIUM,
        })
}

/// Square bordered icon button backed by `gpui_component::button::Button`,
/// matching [`ButtonSize::Md`] (`28 × 28 pt`) or [`ButtonSize::Sm`] (`24 × 24 pt`).
pub fn outlined_icon_button(
    id: impl Into<ElementId>,
    size: ButtonSize,
    disabled: bool,
    _theme: &Theme,
) -> Button {
    let dim = match size {
        ButtonSize::Sm => tokens::size::control_sm(),
        ButtonSize::Md => tokens::size::control_md(),
    };
    let base = Button::new(id)
        .compact()
        .disabled(disabled)
        .rounded(tokens::radius::sm())
        .size(dim)
        .p_0();
    match size {
        ButtonSize::Sm => base.small(),
        ButtonSize::Md => base,
    }
}

/// The leading icon, destination and shortcut share one activation target.
#[allow(clippy::too_many_arguments)]
pub fn dialog_action(
    id: &'static str,
    focus: &gpui::FocusHandle,
    label: String,
    enabled: bool,
    foreground: gpui::Hsla,
    indicator: impl gpui::IntoElement,
    destination: Option<&str>,
    shortcut: Option<&str>,
    theme: &Theme,
) -> Button {
    use gpui::{div, prelude::*};
    button(id, ButtonVariant::Ghost, ButtonSize::Md, !enabled, theme)
        .track_focus(focus)
        .accessibility_label(label.clone())
        .h(px(38.0))
        .w_full()
        .child(
            div()
                .flex()
                .w_full()
                .items_center()
                .gap(px(10.0))
                .text_size(tokens::font::headline())
                .text_color(foreground)
                .child(indicator)
                .child(div().min_w_0().flex_1().truncate().child(label))
                .when_some(destination, |row, destination| {
                    row.child(
                        div()
                            .id("commit-push-destination")
                            .min_w_0()
                            .max_w(gpui::relative(0.5))
                            .truncate()
                            .text_size(tokens::font::subhead())
                            .text_color(theme.text_secondary)
                            .tooltip(super::tooltip::Tooltip::text(destination.to_owned()))
                            .child(destination.to_owned()),
                    )
                })
                .when_some(shortcut, |row, shortcut| {
                    row.child(super::kbd(shortcut.to_owned()).text_color(if enabled {
                        theme.text_secondary
                    } else {
                        theme.text_ghost
                    }))
                }),
        )
}
