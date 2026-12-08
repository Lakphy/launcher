//! Launcher's tooltip surface.
//!
//! GPUI already owns tooltip *behaviour* — hover timing, placement, dismissal —
//! through `InteractiveElement::tooltip`, which asks only for a view to render.
//! This is that view, and nothing more.

use gpui::{
    AnyView, App, AppContext, IntoElement, ParentElement, Render, SharedString, Styled, Window,
    div, px,
};

use crate::theme::Theme;
use crate::ui::tokens;

/// A single-line hint.
pub struct Tooltip {
    label: SharedString,
}

impl Tooltip {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
        }
    }

    /// Build the view GPUI's `.tooltip(..)` expects.
    pub fn build(self, _window: &mut Window, cx: &mut App) -> AnyView {
        cx.new(|_| self).into()
    }

    /// Shorthand for the overwhelmingly common case:
    /// `.tooltip(Tooltip::text("Copy message"))`.
    pub fn text(
        label: impl Into<SharedString>,
    ) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
        let label = label.into();
        move |window, cx| Tooltip::new(label.clone()).build(window, cx)
    }
}

impl Render for Tooltip {
    fn render(&mut self, _window: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        let theme = Theme::current(cx);
        // The outer wrapper is transparent and only offsets the card from the
        // cursor; the shadow needs a parent that does not clip it.
        div().pt(tokens::space::xs()).pl(px(2.0)).child(
            // GPUI lays tooltips out as window roots, outside the launcher view.
            div()
                .font(crate::assets::sans_font())
                .px(tokens::space::sm())
                .py(px(5.0))
                .rounded(tokens::radius::sm())
                .border_1()
                .border_color(theme.border_strong)
                .bg(theme.raised)
                .flex()
                .items_center()
                .gap(px(6.0))
                .text_size(tokens::font::subhead())
                .line_height(tokens::font::subhead_line())
                .text_color(theme.text)
                .child(self.label.clone()),
        )
    }
}
