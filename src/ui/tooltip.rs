//! Launcher's tooltip surface, backed by `gpui_component::tooltip::Tooltip`.
//!
//! Keeps Launcher's compact `Tooltip::text(...)` / `Tooltip::new(...)` API so
//! call sites share GPUI Kit's styled tooltip surface (including keyboard
//! shortcut badges via [`Tooltip::with_action`]) while preserving Launcher's
//! bundled sans + CJK fallback font stack.

use gpui::{
    Action, AnyView, App, AppContext, IntoElement, ParentElement, Render, SharedString, Styled,
    Window, div, px,
};
use gpui_component::tooltip::Tooltip as KitTooltip;

use crate::theme::Theme;
use crate::ui::tokens;

/// A single-line hint, optionally paired with a bound action's shortcut chip.
pub struct Tooltip {
    label: SharedString,
    action: Option<(Box<dyn Action>, Option<SharedString>)>,
}

impl Tooltip {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            action: None,
        }
    }

    /// Attach an action so the tooltip displays its resolved keyboard shortcut.
    #[allow(dead_code)]
    pub fn with_action(
        mut self,
        action: &dyn Action,
        context: Option<&str>,
    ) -> Self {
        self.action = Some((action.boxed_clone(), context.map(SharedString::new)));
        self
    }

    /// Build the view GPUI's `.tooltip(..)` expects.
    pub fn build(self, window: &mut Window, cx: &mut App) -> AnyView {
        if cx.has_global::<gpui_component::Theme>() {
            let mut tip = KitTooltip::new(self.label).font(crate::assets::sans_font());
            if let Some((action, context)) = &self.action {
                tip = tip.action(action.as_ref(), context.as_deref());
            }
            return tip.build(window, cx);
        }
        cx.new(|_| FallbackTooltip { label: self.label }).into()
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

/// Headless fallback for unit tests that construct views without calling
/// `gpui_component::init(cx)`.
struct FallbackTooltip {
    label: SharedString,
}

impl Render for FallbackTooltip {
    fn render(&mut self, _window: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        let theme = Theme::current(cx);
        div().pt(tokens::space::xs()).pl(px(2.0)).child(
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
