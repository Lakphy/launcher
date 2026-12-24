//! Height hints for virtualized lists.

use gpui::{IntoElement, ListState, Pixels, Styled, canvas};

/// GPUI forgets every height hint on a list's first layout and whenever its
/// width or padding changes, so unmeasured rows count as zero height and the
/// scrollbar collapses to the rows on screen. Placed after the list among its
/// siblings, this runs right after the list's prepaint and, only on a frame
/// whose width changed, seeds every unmeasured row with `height`. Rows the
/// layout just measured keep their size as the hint and are measured again
/// next frame.
pub fn keep_item_height_hints(state: &ListState, height: Pixels) -> impl IntoElement {
    let previous_width = state.viewport_bounds().size.width;
    let state = state.clone();
    canvas(
        move |_, window, _| {
            if state.viewport_bounds().size.width != previous_width && state.item_count() > 0 {
                state.clone().with_uniform_item_height(height);
                let view = window.current_view();
                window.on_next_frame(move |_, cx| cx.notify(view));
            }
        },
        |_, _, _, _| {},
    )
    .absolute()
    .size_0()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{
        Context, ListAlignment, Render, TestAppContext, VisualTestContext, Window, div, list,
        prelude::*, px, size,
    };

    struct Rows {
        state: ListState,
        width: Pixels,
    }

    impl Render for Rows {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .w(self.width)
                .h(px(100.))
                .relative()
                .child(
                    list(self.state.clone(), |_, _, _| {
                        div().h(px(20.)).into_any_element()
                    })
                    .size_full(),
                )
                .child(keep_item_height_hints(&self.state, px(20.)))
        }
    }

    #[gpui::test]
    fn width_changes_keep_the_full_scroll_extent(cx: &mut TestAppContext) {
        let state = ListState::new(50, ListAlignment::Top, px(100.));
        let (view, cx) = cx.add_window_view(|_, _| Rows {
            state: state.clone(),
            width: px(200.),
        });
        let draw = |cx: &mut VisualTestContext| {
            cx.draw(
                gpui::point(px(0.), px(0.)),
                size(px(400.), px(100.)),
                |_, _| view.clone().into_any_element(),
            );
            cx.run_until_parked();
        };

        draw(cx);
        assert_eq!(state.max_offset_for_scrollbar().y, px(900.));

        view.update(cx, |rows, _| rows.width = px(300.));
        draw(cx);
        assert_eq!(state.max_offset_for_scrollbar().y, px(900.));
    }
}
