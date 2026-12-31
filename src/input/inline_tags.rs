//! Appearance shared by the editable composer and read-only user messages.
//! Text stays in the surrounding shaped line for wrapping and selection.
use crate::theme::{TagPalette, TagTone};
use gpui::{
    App, BorderStyle, Bounds, Pixels, SharedString, TransformationMatrix, Window, point, px, quad,
    size,
};

const ICON_SIZE: f32 = 11.5;
const ICON_INSET: f32 = 5.5;
const OUTER_MARGIN: f32 = 2.0;

pub(crate) fn attachment_style(
    name: &str,
    is_dir: bool,
    is_image: bool,
) -> (TagTone, &'static str) {
    if is_dir {
        (TagTone::Folder, "icons/folder.svg")
    } else if is_image {
        (TagTone::Image, "icons/file-types/image.svg")
    } else {
        (TagTone::File, crate::app::file_icon_for_name(name))
    }
}

/// The composer shapes three figure spaces before a tag and reserves room
/// for a removal button at the end. Messages only need a small trailing gap.
pub(crate) fn readonly_padding(font_size: Pixels) -> (Pixels, Pixels) {
    let left = (font_size * 1.8).max(px(OUTER_MARGIN + ICON_INSET + ICON_SIZE + 3.0));
    (left, (font_size * 0.6).max(px(OUTER_MARGIN + 4.0)))
}

/// Inset one wrapped row. Only the two outer ends of the tag have a gutter.
pub(crate) fn pill_bounds(mut row: Bounds<Pixels>, first: bool, last: bool) -> Bounds<Pixels> {
    let inset_y = px(1.25);
    row.origin.y += inset_y;
    row.size.height = (row.size.height - inset_y * 2.0).max(px(14.0));
    let margin = px(OUTER_MARGIN);
    if first && row.size.width > margin * 2.0 {
        row.origin.x += margin;
        row.size.width -= margin;
    }
    if last && row.size.width > margin * 2.0 {
        row.size.width -= margin;
    }
    row
}

pub(crate) fn paint_tag(
    rects: &[Bounds<Pixels>],
    icon: &'static str,
    palette: TagPalette,
    hovered: bool,
    window: &mut Window,
    cx: &mut App,
) {
    for (row, &rect) in rects.iter().enumerate() {
        paint_tag_row(
            rect,
            (row == 0).then_some(icon),
            palette,
            hovered,
            window,
            cx,
        );
    }
}

/// Paint each row independently so a cached layout can be translated into
/// window coordinates without allocating a temporary list of rectangles.
pub(crate) fn paint_tag_row(
    rect: Bounds<Pixels>,
    icon: Option<&'static str>,
    palette: TagPalette,
    hovered: bool,
    window: &mut Window,
    cx: &mut App,
) {
    if !rect.intersects(&window.content_mask().bounds) {
        return;
    }
    let (bg, border) = if hovered {
        (palette.bg_hover, palette.border_hover)
    } else {
        (palette.bg, palette.border)
    };
    window.paint_quad(quad(rect, px(5.0), bg, px(1.0), border, BorderStyle::Solid));
    let Some(icon) = icon else { return };
    let icon_size = px(ICON_SIZE);
    let icon_bounds = Bounds::new(
        point(
            rect.left() + px(ICON_INSET),
            rect.top() + (rect.size.height - icon_size) * 0.5,
        ),
        size(icon_size, icon_size),
    );
    let _ = window.paint_svg(
        icon_bounds,
        SharedString::new_static(icon),
        None,
        TransformationMatrix::unit(),
        palette.icon,
        cx,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_insets_leave_room_for_the_icon_and_only_trim_outer_edges() {
        for font_size in [10., 14., 22.] {
            let (left, right) = readonly_padding(px(font_size));
            let row = Bounds::new(point(px(0.), px(0.)), size(left + px(30.) + right, px(23.)));
            let first = pill_bounds(row, true, false);
            let middle = pill_bounds(row, false, false);
            let last = pill_bounds(row, false, true);
            let whole = pill_bounds(row, true, true);
            assert!(whole.left() + px(ICON_INSET + ICON_SIZE) < left);
            assert!(whole.right() > left + px(30.));
            assert_eq!(first.left(), whole.left());
            assert_eq!(last.right(), whole.right());
            assert_eq!(first.right(), row.right());
            assert_eq!(last.left(), row.left());
            assert_eq!(middle.size.width, row.size.width);
            assert_eq!(middle.center().y, row.center().y);
        }
    }
}
