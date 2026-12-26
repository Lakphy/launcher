//! Reusable layout primitives for Launcher's left sidebar.
//!
//! Both the workspace sidebar (chat + dashboards) and the settings sidebar
//! render through these primitives so switching routes never shifts geometry,
//! padding, row rhythm, scroll chrome, or footer alignment.

use gpui::{
    AnyElement, App, Div, ElementId, FontWeight, InteractiveElement, IntoElement, ParentElement,
    SharedString, Stateful, StatefulInteractiveElement, Styled, Window, div,
    prelude::FluentBuilder, px,
};

use crate::theme::Theme;

use super::{icon, tokens};

/// Horizontal inset shared by every sidebar region (header, body, footer).
/// Matches [`tokens::size::WINDOW_EDGE_INSET`] so rows sit 4 pt from the
/// window edge and leave a matching 4 pt gutter beside the floating card.
pub const PADDING_X: f32 = tokens::size::WINDOW_EDGE_INSET;

/// Vertical breathing room between the pinned top action/nav group and the
/// scrollable body beneath it.
pub const SECTION_GAP: f32 = 10.0;

/// Vertical gap between sibling navigation/action rows in a sidebar list.
pub const NAV_ITEM_GAP: f32 = 2.0;

/// Horizontal padding inside a standard sidebar navigation/action row.
pub const NAV_ITEM_PADDING_X: f32 = 6.0;

/// Shared outer shell for the left layout sidebar across every route.
///
/// Owns the column width, background fill, titlebar slot, pinned top section
/// (`PADDING_X` + `SECTION_GAP`), flexible body slot, and pinned 36 pt footer
/// chrome (`TITLEBAR_HEIGHT` + `PADDING_X`).
#[derive(IntoElement)]
pub struct SidebarShell {
    width: f32,
    titlebar: Option<AnyElement>,
    header: Option<AnyElement>,
    body: Option<AnyElement>,
    footer: Option<AnyElement>,
}

impl SidebarShell {
    pub fn new(width: f32) -> Self {
        Self {
            width,
            titlebar: None,
            header: None,
            body: None,
            footer: None,
        }
    }

    pub fn titlebar(mut self, titlebar: impl IntoElement) -> Self {
        self.titlebar = Some(titlebar.into_any_element());
        self
    }

    pub fn header(mut self, header: impl IntoElement) -> Self {
        self.header = Some(header.into_any_element());
        self
    }

    pub fn body(mut self, body: impl IntoElement) -> Self {
        self.body = Some(body.into_any_element());
        self
    }

    pub fn footer(mut self, footer: impl IntoElement) -> Self {
        self.footer = Some(footer.into_any_element());
        self
    }
}

impl gpui::RenderOnce for SidebarShell {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = Theme::current(cx);
        div()
            .w(px(self.width))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .bg(theme.sidebar)
            .children(self.titlebar)
            .when_some(self.header, |shell, header| {
                shell.child(
                    div()
                        .flex_none()
                        .w_full()
                        .min_w_0()
                        .px(px(PADDING_X))
                        .pb(px(SECTION_GAP))
                        .child(header),
                )
            })
            .children(self.body)
            .when_some(self.footer, |shell, footer| {
                shell.child(
                    div()
                        .flex_none()
                        .w_full()
                        .h(tokens::size::titlebar_height())
                        .px(px(PADDING_X))
                        .flex()
                        .items_center()
                        .child(footer),
                )
            })
    }
}

/// Vertical stack of sidebar navigation or action rows with consistent row
/// rhythm and keyboard tab grouping.
pub fn nav_list() -> Div {
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(NAV_ITEM_GAP))
        .tab_group()
}

/// Standard 32 pt sidebar navigation or action row with a 20 × 20 pt leading
/// icon slot, single-line truncating label, jitter-free keyboard focus ring,
/// and unified resting / hover / active / selected states.
pub fn nav_item(
    id: impl Into<ElementId>,
    icon_path: &'static str,
    label: impl Into<SharedString>,
    selected: bool,
    theme: &Theme,
) -> Stateful<Div> {
    let label = label.into();
    let foreground = if selected {
        theme.text
    } else {
        theme.text_secondary
    };
    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(label.clone())
        .aria_selected(selected)
        .tab_index(0)
        .w_full()
        .min_w_0()
        .h(px(tokens::size::ROW_STANDARD))
        .flex_none()
        .px(px(NAV_ITEM_PADDING_X))
        .rounded(tokens::radius::sm())
        .border_1()
        .border_color(gpui::transparent_black())
        .flex()
        .items_center()
        .gap(tokens::space::sm())
        .cursor_pointer()
        .text_size(tokens::font::body())
        .line_height(tokens::font::body_line())
        .when(selected, |element| element.font_weight(FontWeight::MEDIUM))
        .text_color(foreground)
        .focus_visible(|style| style.border_color(theme.accent))
        .when(selected, |element| {
            element.bg(theme.sidebar_item_background)
        })
        .when(!selected, |element| {
            element.hover(|element| element.bg(theme.sidebar_item_hover))
        })
        .active(|element| element.bg(theme.sidebar_item_active))
        .child(
            div()
                .size(tokens::size::control_xs())
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .child(icon(icon_path, tokens::size::ICON_MD, foreground)),
        )
        .child(div().flex_1().min_w_0().truncate().child(label))
}

/// Flexible scrollable body region for a sidebar, pairing an overlay vertical
/// scrollbar with a 1 px top hairline divider once content scrolls beneath the
/// pinned header.
pub fn scroll_body(
    id: impl Into<ElementId>,
    scrolled: bool,
    content: impl IntoElement,
    scrollbar: impl IntoElement,
    theme: &Theme,
) -> Stateful<Div> {
    div()
        .id(id)
        .flex_1()
        .min_h_0()
        .w_full()
        .relative()
        .child(content)
        .child(scrollbar)
        .when(scrolled, |scroll| {
            scroll.child(
                super::h_divider(theme.border)
                    .absolute()
                    .top_0()
                    .left_0()
                    .w_full(),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidebar_layout_tokens_align_with_window_chrome() {
        assert_eq!(PADDING_X, tokens::size::WINDOW_EDGE_INSET);
        assert!(NAV_ITEM_GAP > 0.0 && NAV_ITEM_GAP <= tokens::space::XS);
        assert!(SECTION_GAP > NAV_ITEM_GAP);
    }
}
