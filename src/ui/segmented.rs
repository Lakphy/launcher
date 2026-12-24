use gpui::{Context, ElementId, SharedString, Window};
use gpui_component::Sizable as _;
use gpui_component::tab::{Tab, TabBar};

/// Build a macOS-style segmented control backed by `gpui-component`'s
/// [`TabBar::segmented`], with animated sliding selection indicator,
/// Left/Right/Home/End keyboard navigation, and AccessKit tab-list semantics.
pub fn control<E, I, L>(
    id: impl Into<ElementId>,
    selected_index: usize,
    compact: bool,
    labels: I,
    cx: &mut Context<E>,
    on_select: impl Fn(&mut E, usize, &mut Window, &mut Context<E>) + 'static,
) -> TabBar
where
    E: 'static,
    I: IntoIterator<Item = L>,
    L: Into<SharedString>,
{
    let bar = TabBar::new(id)
        .segmented()
        .selected_index(selected_index)
        .children(labels.into_iter().map(|label| Tab::new().label(label)))
        .on_click(cx.listener(move |this, index: &usize, window, cx| {
            on_select(this, *index, window, cx);
        }));

    if compact { bar.small() } else { bar }
}
