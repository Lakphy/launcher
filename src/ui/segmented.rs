use gpui::{Context, ElementId, Window};
use gpui_component::Sizable as _;
use gpui_component::tab::{Tab, TabBar};

/// Build a macOS-style segmented control backed by `gpui-component`'s
/// [`TabBar::segmented`], with animated sliding selection indicator,
/// Left/Right/Home/End keyboard navigation, and AccessKit tab-list semantics.
pub fn control<E: 'static>(
    id: impl Into<ElementId>,
    selected_index: usize,
    compact: bool,
    tabs: impl IntoIterator<Item = impl Into<Tab>>,
    cx: &mut Context<E>,
    on_select: impl Fn(&mut E, usize, &mut Window, &mut Context<E>) + 'static,
) -> TabBar {
    let bar = TabBar::new(id)
        .segmented()
        .selected_index(selected_index)
        .children(tabs)
        .on_click(cx.listener(move |this, index: &usize, window, cx| {
            on_select(this, *index, window, cx);
        }));

    if compact { bar.small() } else { bar }
}
