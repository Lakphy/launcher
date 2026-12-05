//! Global design tokens for Launcher.
//!
//! All values here are compile-time constants or trivial inline helpers so
//! reading them in hot `render` paths costs zero allocations and zero extra
//! layout work.
//!
//! The scale follows Apple's macOS Human Interface Guidelines:
//! - Four-step concentric corner-radius ladder (`radius`)
//! - Clear five-step semantic typography scale anchored at 13 pt (`font`)
//! - macOS-standard control and hit-target sizes anchored at 28 pt (`size`)
//! - 4 pt spatial rhythm (`space`)
//!
//! Launcher intentionally avoids drop shadows and expresses surface hierarchy
//! through crisp 1 px hairline borders and surface contrast.

/// Four-step corner-radius ladder plus concentric inner-radius calculation.
///
/// Nested rounded shapes should derive their radius via [`radius::concentric`]
/// so inner edges stay optically parallel to their container and GPUI's
/// rectangular `overflow_hidden` never clips corners harshly.
pub mod radius {
    use gpui::{Pixels, px};

    /// Tiny inline indicators: checkboxes, inline badges, code washes, compact close buttons.
    pub const XS: f32 = 4.0;
    /// Standard controls: toolbar icon buttons, menu rows, text fields, segmented items, chips.
    pub const SM: f32 = 6.0;
    /// Mid-level surfaces: cards, dropdown menus, popovers, tooltips, activity cards, toast banners.
    pub const MD: f32 = 10.0;
    /// Primary containers: composer, settings grouped cards, modals, command palette, message bubbles.
    pub const LG: f32 = 14.0;

    /// Compute the optically concentric inner radius for a child inset by
    /// `inset` logical pixels inside a container with `outer` corner radius.
    #[inline]
    pub const fn concentric(outer: f32, inset: f32) -> f32 {
        let inner = outer - inset;
        if inner > XS { inner } else { XS }
    }

    #[inline]
    pub const fn xs() -> Pixels {
        px(XS)
    }

    #[inline]
    pub const fn sm() -> Pixels {
        px(SM)
    }

    #[inline]
    pub const fn md() -> Pixels {
        px(MD)
    }

    #[inline]
    pub const fn lg() -> Pixels {
        px(LG)
    }
}

/// Semantic typography scale anchored on macOS's 13 pt default UI body size.
///
/// Every helper returns [`Rems`] via [`crate::theme::sp`], so chrome typography
/// scales smoothly with the user's UI Font Size preference while maintaining
/// clear visual rhythm between headings, primary labels, secondary copy, and
/// fine captions.
pub mod font {
    use gpui::Rems;

    use crate::theme::sp;

    /// Large hero display figures (e.g. Usage total spend).
    pub const DISPLAY: f32 = 30.0;

    /// Top-level page headers and onboarding headlines.
    pub const PAGE_TITLE: f32 = 20.0;
    pub const PAGE_TITLE_LINE: f32 = 26.0;

    /// Modal/sheet titles and major section titles.
    pub const TITLE: f32 = 16.0;
    pub const TITLE_LINE: f32 = 22.0;

    /// Settings row titles, card titles, primary list headlines.
    pub const HEADLINE: f32 = 14.0;
    pub const HEADLINE_LINE: f32 = 20.0;

    /// macOS default UI body: sidebar items, menu entries, buttons, inputs, toolbar title.
    pub const BODY: f32 = 13.0;
    pub const BODY_LINE: f32 = 18.0;

    /// Secondary descriptions, chips, tabs, tooltips, metadata, helper text.
    pub const SUBHEAD: f32 = 12.0;
    pub const SUBHEAD_LINE: f32 = 16.0;

    /// Section kickers, timestamps, badges, keyboard shortcuts, fine captions.
    pub const CAPTION: f32 = 11.0;
    pub const CAPTION_LINE: f32 = 14.0;

    #[inline]
    pub fn display() -> Rems {
        sp(DISPLAY)
    }

    #[inline]
    pub fn page_title() -> Rems {
        sp(PAGE_TITLE)
    }

    #[inline]
    pub fn page_title_line() -> Rems {
        sp(PAGE_TITLE_LINE)
    }

    #[inline]
    pub fn title() -> Rems {
        sp(TITLE)
    }

    #[inline]
    pub fn title_line() -> Rems {
        sp(TITLE_LINE)
    }

    #[inline]
    pub fn headline() -> Rems {
        sp(HEADLINE)
    }

    #[inline]
    pub fn headline_line() -> Rems {
        sp(HEADLINE_LINE)
    }

    #[inline]
    pub fn body() -> Rems {
        sp(BODY)
    }

    #[inline]
    pub fn body_line() -> Rems {
        sp(BODY_LINE)
    }

    #[inline]
    pub fn subhead() -> Rems {
        sp(SUBHEAD)
    }

    #[inline]
    pub fn subhead_line() -> Rems {
        sp(SUBHEAD_LINE)
    }

    #[inline]
    pub fn caption() -> Rems {
        sp(CAPTION)
    }

    #[inline]
    pub fn caption_line() -> Rems {
        sp(CAPTION_LINE)
    }
}

/// Control dimensions, hit-target floors, and icon sizes aligned to macOS HIG
/// (28 × 28 pt default control size, 20 × 20 pt minimum hit target).
pub mod size {
    use gpui::{Pixels, px};

    /// Uniform inset between the window edges and floating surfaces / edge
    /// toolbar controls (4 pt).
    pub const WINDOW_EDGE_INSET: f32 = super::space::XS;
    /// Default macOS toolbar & header icon button size (28 × 28 pt).
    pub const TOOLBAR_BUTTON: f32 = 28.0;
    /// Compact unified window titlebar height: hosts 28 pt toolbar controls
    /// with `WINDOW_EDGE_INSET` (4 pt) breathing room above and below (36 pt).
    pub const TITLEBAR_HEIGHT: f32 = TOOLBAR_BUTTON + 2.0 * WINDOW_EDGE_INSET;
    /// Native macOS standard window button frame size (14 × 14 pt on macOS 26+).
    pub const MACOS_TRAFFIC_LIGHT_SIZE: f32 = 14.0;
    /// Equal left & top inset for macOS traffic lights so they sit vertically
    /// centered inside `TITLEBAR_HEIGHT` (`(36 - 14) / 2 = 11 pt`) with
    /// identical distance from the top and left window edges.
    pub const MACOS_TRAFFIC_LIGHT_INSET: f32 =
        (TITLEBAR_HEIGHT - MACOS_TRAFFIC_LIGHT_SIZE) / 2.0;
    /// Total width spanned by macOS's three traffic-light buttons (3×14 + 2×9).
    pub const MACOS_TRAFFIC_LIGHT_GROUP_WIDTH: f32 = 60.0;
    /// Leading titlebar clearance reserved for macOS traffic lights, with equal
    /// `MACOS_TRAFFIC_LIGHT_INSET` breathing room on both left and right sides.
    pub const MACOS_TRAFFIC_LIGHT_CLEARANCE: f32 =
        MACOS_TRAFFIC_LIGHT_INSET + MACOS_TRAFFIC_LIGHT_GROUP_WIDTH + MACOS_TRAFFIC_LIGHT_INSET;
    /// Compact inline icon button (≥ 20 pt macOS minimum).
    pub const CONTROL_XS: f32 = 20.0;
    /// Secondary inline icon button / compact control.
    pub const CONTROL_SM: f32 = 24.0;
    /// Standard button, text field, outlined chip, segmented control, and tab height.
    pub const CONTROL_MD: f32 = 28.0;
    /// Prominent form input / dialog action row height.
    pub const CONTROL_LG: f32 = 34.0;

    /// Menu row and dense picker row height.
    pub const ROW_COMPACT: f32 = 26.0;
    /// Sidebar action & navigation row height.
    pub const ROW_STANDARD: f32 = 32.0;

    /// Tiny disclosure chevrons, checkmarks, inline indicators.
    pub const ICON_XS: f32 = 11.0;
    /// Menu icons, inline chip icons, metadata glyphs.
    pub const ICON_SM: f32 = 13.0;
    /// Toolbar and sidebar navigation icons.
    pub const ICON_MD: f32 = 15.0;
    /// Feature cards, onboarding marks, empty-state glyphs.
    pub const ICON_LG: f32 = 18.0;

    #[inline]
    pub const fn window_edge_inset() -> Pixels {
        px(WINDOW_EDGE_INSET)
    }

    #[inline]
    pub const fn titlebar_height() -> Pixels {
        px(TITLEBAR_HEIGHT)
    }

    #[inline]
    pub const fn toolbar_button() -> Pixels {
        px(TOOLBAR_BUTTON)
    }

    #[inline]
    pub const fn control_xs() -> Pixels {
        px(CONTROL_XS)
    }

    #[inline]
    pub const fn control_sm() -> Pixels {
        px(CONTROL_SM)
    }

    #[inline]
    pub const fn control_md() -> Pixels {
        px(CONTROL_MD)
    }

    #[inline]
    pub const fn control_lg() -> Pixels {
        px(CONTROL_LG)
    }
}

/// 4 pt spatial rhythm scale for consistent padding and gaps.
pub mod space {
    use gpui::{Pixels, px};

    pub const XS: f32 = 4.0;
    pub const SM: f32 = 8.0;
    pub const MD: f32 = 12.0;
    pub const LG: f32 = 16.0;
    pub const XL: f32 = 20.0;
    pub const XXL: f32 = 24.0;

    #[inline]
    pub const fn xs() -> Pixels {
        px(XS)
    }

    #[inline]
    pub const fn sm() -> Pixels {
        px(SM)
    }

    #[inline]
    pub const fn md() -> Pixels {
        px(MD)
    }

    #[inline]
    pub const fn lg() -> Pixels {
        px(LG)
    }

    #[inline]
    pub const fn xl() -> Pixels {
        px(XL)
    }

    #[inline]
    pub const fn xxl() -> Pixels {
        px(XXL)
    }
}

/// Modal and overlay backdrop scrim colors.
pub mod scrim {
    use gpui::{Hsla, hsla};

    use crate::theme::Theme;

    /// Standard modal dialog / command palette dimming backdrop.
    #[inline]
    pub fn modal(theme: &Theme) -> Hsla {
        if theme.is_dark {
            hsla(0.0, 0.0, 0.0, 0.34)
        } else {
            hsla(0.0, 0.0, 0.0, 0.16)
        }
    }

    /// Deep lightbox backdrop for full-screen media inspection.
    #[inline]
    pub fn media() -> Hsla {
        hsla(0.0, 0.0, 0.0, 0.82)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn radius_ladder_is_strictly_increasing_and_concentric() {
        assert!(radius::XS < radius::SM);
        assert!(radius::SM < radius::MD);
        assert!(radius::MD < radius::LG);
        assert_eq!(radius::concentric(radius::LG, 4.0), 10.0);
        assert_eq!(radius::concentric(radius::MD, 1.0), 9.0);
        assert_eq!(radius::concentric(radius::SM, 10.0), radius::XS);
    }

    #[test]
    fn typography_scale_is_monotonically_ordered_above_macos_minimum() {
        assert!(font::CAPTION >= 10.0);
        assert!(font::CAPTION < font::SUBHEAD);
        assert!(font::SUBHEAD < font::BODY);
        assert!(font::BODY < font::HEADLINE);
        assert!(font::HEADLINE < font::TITLE);
        assert!(font::TITLE < font::PAGE_TITLE);
        assert!(font::PAGE_TITLE < font::DISPLAY);
    }

    #[test]
    fn scrim_darkens_more_in_dark_mode() {
        let dark = crate::theme::Theme::dark();
        let light = crate::theme::Theme::light();
        assert!(scrim::modal(&dark).a > scrim::modal(&light).a);
        assert!(scrim::media().a > scrim::modal(&dark).a);
    }

    #[test]
    fn control_sizes_respect_macos_hit_target_floors() {
        assert!(size::CONTROL_XS >= 20.0);
        assert!(size::CONTROL_SM >= 20.0);
        assert_eq!(size::TOOLBAR_BUTTON, 28.0);
        assert_eq!(size::CONTROL_MD, 28.0);
    }

    #[test]
    fn titlebar_geometry_aligns_traffic_lights_and_edge_insets() {
        assert_eq!(size::WINDOW_EDGE_INSET, space::XS);
        assert_eq!(
            size::TITLEBAR_HEIGHT,
            size::TOOLBAR_BUTTON + 2.0 * size::WINDOW_EDGE_INSET
        );
        assert_eq!(
            size::MACOS_TRAFFIC_LIGHT_SIZE + 2.0 * size::MACOS_TRAFFIC_LIGHT_INSET,
            size::TITLEBAR_HEIGHT
        );
        assert_eq!(
            size::MACOS_TRAFFIC_LIGHT_CLEARANCE,
            size::MACOS_TRAFFIC_LIGHT_INSET * 2.0 + size::MACOS_TRAFFIC_LIGHT_GROUP_WIDTH
        );
    }
}
