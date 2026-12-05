use gpui::{
    AnyElement, App, Div, ElementId, InteractiveElement, Interactivity, ParentElement, RenderOnce,
    Stateful, StyleRefinement, Styled, Window, div, prelude::*, px,
};

use crate::input::TextInput;
use crate::theme::Theme;

use super::{icon, tokens};

/// The one-line text box shell: a fixed-height bordered field around a
/// [`TextInput`], with an optional leading icon, optional trailing controls,
/// invalid styling, and an accent border while focused.
///
/// The embedded input must stay single-line (the default mode) — that is
/// what keeps the text from wrapping and slides overlong content under the
/// clipped viewport instead of growing out of the fixed-height shell.
/// Construction stays at the call site because the entity needs the window;
/// this component owns everything visual.
#[derive(IntoElement)]
pub struct TextField {
    base: Stateful<Div>,
    input: gpui::Entity<TextInput>,
    icon: Option<(&'static str, f32)>,
    trailing: Vec<AnyElement>,
    compact: bool,
    invalid: bool,
}

impl TextField {
    pub fn new(id: impl Into<ElementId>, input: gpui::Entity<TextInput>) -> Self {
        Self {
            base: div().id(id),
            input,
            icon: None,
            trailing: Vec::new(),
            compact: false,
            invalid: false,
        }
    }

    /// Leading icon, tinted tertiary like the address bar's lock.
    pub fn icon(mut self, path: &'static str, size: f32) -> Self {
        self.icon = Some((path, size));
        self
    }

    /// Compact 24 pt height for dense inline bars (such as file search).
    pub fn compact(mut self) -> Self {
        self.compact = true;
        self
    }

    /// Mark the field invalid with a danger border.
    pub fn invalid(mut self, invalid: bool) -> Self {
        self.invalid = invalid;
        self
    }

    /// Append a trailing inline control inside the field shell.
    pub fn trailing(mut self, element: impl IntoElement) -> Self {
        self.trailing.push(element.into_any_element());
        self
    }
}

impl Styled for TextField {
    fn style(&mut self) -> &mut StyleRefinement {
        self.base.style()
    }
}

impl InteractiveElement for TextField {
    fn interactivity(&mut self) -> &mut Interactivity {
        self.base.interactivity()
    }
}

impl ParentElement for TextField {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.base.extend(elements);
    }
}

impl RenderOnce for TextField {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = Theme::current(cx);
        let focused = self.input.read(cx).is_visually_focused(window);
        let (height, pad_x, gap, text_size, line_height) = if self.compact {
            (
                tokens::size::control_sm(),
                px(6.0),
                px(4.0),
                tokens::font::subhead(),
                tokens::font::subhead_line(),
            )
        } else {
            (
                tokens::size::control_md(),
                tokens::space::sm(),
                px(6.0),
                tokens::font::body(),
                tokens::font::body_line(),
            )
        };
        let border_color = if self.invalid {
            theme.danger
        } else if focused {
            theme.input_border_focus
        } else {
            theme.border
        };

        self.base
            .h(height)
            .px(pad_x)
            .rounded(tokens::radius::sm())
            .border_1()
            .border_color(border_color)
            .when(!focused && !self.invalid, |element| {
                element.hover(|style| style.border_color(theme.border_strong))
            })
            .bg(theme.composer)
            .flex()
            .items_center()
            .gap(gap)
            .text_size(text_size)
            .line_height(line_height)
            .when_some(self.icon, |element, (path, size)| {
                element.child(icon(path, size, theme.text_tertiary))
            })
            .child(div().min_w_0().flex_1().child(self.input))
            .children(self.trailing)
    }
}
