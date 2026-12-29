use gpui::{App, Global, Hsla, Rems, Window, WindowAppearance, hsla, rems, rgb, transparent_black};

pub use launcher_client::theme::ThemePreference;

/// Scaled pixels: a dimension authored at the default 14px UI font size,
/// expressed in rems so the UI font size setting scales it. The window's rem
/// size *is* the UI font size, so at the default setting this resolves to
/// exactly the authored pixel value.
///
/// Chrome text sizes and their line heights go through here. Content surfaces
/// that already derive from a font-size setting — markdown metrics, the file
/// editor, diff rows, tool-output mono — stay in `px` so they never scale
/// twice.
pub fn sp(value: f32) -> Rems {
    rems(value / launcher_client::persistence::DEFAULT_UI_FONT_SIZE)
}

fn resolves_to_dark(preference: ThemePreference, system_appearance: WindowAppearance) -> bool {
    match preference {
        ThemePreference::System => matches!(
            system_appearance,
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        ),
        ThemePreference::Light => false,
        ThemePreference::Dark => true,
    }
}

fn native_override(preference: ThemePreference) -> Option<bool> {
    match preference {
        ThemePreference::System => None,
        ThemePreference::Light => Some(false),
        ThemePreference::Dark => Some(true),
    }
}

/// Launcher's visual language: a monochrome black/white/gray chrome palette
/// where hierarchy comes from surface contrast, hairline borders, and
/// typography weight, paired with restrained semantic accents (error, warning,
/// success, favorite) and authentic brand marks. On macOS the sidebar's neutral
/// tint is installed as a native translucent layer above Sidebar vibrancy;
/// keeping the GPUI surface clear lets system vibrancy breathe without
/// double-blending.
#[derive(Clone, Copy)]
pub struct Theme {
    pub is_dark: bool,
    pub canvas: Hsla,
    pub sidebar: Hsla,
    /// Selected sidebar row fill.
    pub sidebar_item_background: Hsla,
    /// Pointer hover fill on an unselected sidebar row.
    pub sidebar_item_hover: Hsla,
    /// Active press fill on a sidebar row.
    pub sidebar_item_active: Hsla,
    pub surface: Hsla,
    pub raised: Hsla,
    pub composer: Hsla,
    /// User message bubble fill — distinct from both `surface` and elevated
    /// white/raised cards so bubbles read cleanly in light and dark modes.
    pub bubble: Hsla,
    pub inset: Hsla,
    /// Terminal screen surface: paper-white in light mode, near-black in dark.
    pub terminal: Hsla,
    pub overlay: Hsla,
    pub overlay_strong: Hsla,

    pub border: Hsla,
    pub border_strong: Hsla,
    /// Strengthened border for focused text inputs and the composer card.
    pub input_border_focus: Hsla,

    pub text: Hsla,
    pub text_secondary: Hsla,
    pub text_tertiary: Hsla,
    pub text_ghost: Hsla,

    /// Monochrome primary accent: caret, active switches, checkboxes, focus
    /// rings, and live-activity pulses. Pair solid `bg(theme.accent)` fills
    /// with `theme.on_inverse` foreground ink so both themes stay legible.
    pub accent: Hsla,
    pub resize_handle: Hsla,
    /// Neutral monochrome meter fill in the usage popover.
    pub gauge: Hsla,

    /// Text-selection wash painted *under* the glyphs.
    pub selection: Hsla,
    /// Inline `code` foreground and its rounded wash.
    pub code_text: Hsla,
    pub code_wash: Hsla,
    /// Hyperlink foreground ink in rich markdown prose.
    pub link: Hsla,

    /// High-contrast fill for primary submit controls (send, allow).
    pub inverse: Hsla,
    pub on_inverse: Hsla,

    pub warning: Hsla,
    pub success: Hsla,
    pub favorite: Hsla,
    pub danger: Hsla,
    pub danger_soft: Hsla,
}

// Keep palette construction separate from the helpers used on every frame.
mod palette {
    use super::{Hsla, Theme, hsla, rgb, transparent_black};

    pub(super) fn dark() -> Theme {
        Theme {
            is_dark: true,
            canvas: rgb(0x161618).into(),
            sidebar: if cfg!(target_os = "macos") {
                transparent_black()
            } else {
                rgb(0x161618).into()
            },
            sidebar_item_background: hsla(0.0, 0.0, 1.0, 0.11),
            sidebar_item_hover: hsla(0.0, 0.0, 1.0, 0.055),
            sidebar_item_active: hsla(0.0, 0.0, 1.0, 0.16),
            surface: rgb(0x1B1B1E).into(),
            raised: rgb(0x26262B).into(),
            composer: rgb(0x222226).into(),
            bubble: rgb(0x26262B).into(),
            inset: rgb(0x141416).into(),
            terminal: rgb(0x141416).into(),
            overlay: hsla(0.0, 0.0, 1.0, 0.06),
            overlay_strong: hsla(0.0, 0.0, 1.0, 0.11),

            border: hsla(0.0, 0.0, 1.0, 0.08),
            border_strong: hsla(0.0, 0.0, 1.0, 0.15),
            input_border_focus: hsla(0.0, 0.0, 1.0, 0.32),

            text: rgb(0xE6E7EA).into(),
            text_secondary: rgb(0xB4B7BE).into(),
            text_tertiary: rgb(0x9AA0A6).into(),
            text_ghost: rgb(0x70747D).into(),

            accent: rgb(0xF2F2F4).into(),
            resize_handle: rgb(0xA1A1AA).into(),
            gauge: rgb(0xD4D4D8).into(),

            selection: hsla(0.0, 0.0, 1.0, 0.20),
            code_text: rgb(0xE6E7EA).into(),
            code_wash: hsla(0.0, 0.0, 1.0, 0.08),
            link: rgb(0x8AB4F8).into(),

            inverse: rgb(0xF2F2F4).into(),
            on_inverse: rgb(0x141416).into(),

            warning: rgb(0xE3B341).into(),
            success: rgb(0x3FB950).into(),
            favorite: rgb(0xF5B942).into(),
            danger: rgb(0xF87171).into(),
            danger_soft: Hsla::from(rgb(0xF87171)).opacity(0.14),
        }
    }

    pub(super) fn light() -> Theme {
        Theme {
            is_dark: false,
            canvas: rgb(0xFFFFFF).into(),
            sidebar: if cfg!(target_os = "macos") {
                transparent_black()
            } else {
                rgb(0xFAFAFA).into()
            },
            sidebar_item_background: hsla(0.0, 0.0, 0.04, 0.08),
            sidebar_item_hover: hsla(0.0, 0.0, 0.04, 0.04),
            sidebar_item_active: hsla(0.0, 0.0, 0.04, 0.12),
            surface: rgb(0xFFFFFF).into(),
            raised: rgb(0xFFFFFF).into(),
            composer: rgb(0xFFFFFF).into(),
            bubble: rgb(0xF4F4F5).into(),
            inset: rgb(0xFAFAFA).into(),
            terminal: rgb(0xFFFFFF).into(),
            overlay: hsla(0.0, 0.0, 0.04, 0.04),
            overlay_strong: hsla(0.0, 0.0, 0.04, 0.08),

            border: hsla(0.0, 0.0, 0.04, 0.09),
            border_strong: hsla(0.0, 0.0, 0.04, 0.15),
            input_border_focus: hsla(0.0, 0.0, 0.04, 0.30),

            text: rgb(0x1F1F1F).into(),
            text_secondary: rgb(0x444746).into(),
            text_tertiary: rgb(0x5E5E5E).into(),
            text_ghost: rgb(0x75757A).into(),

            accent: rgb(0x1F1F1F).into(),
            resize_handle: rgb(0x52525B).into(),
            gauge: rgb(0x18181B).into(),

            selection: hsla(0.0, 0.0, 0.04, 0.14),
            code_text: rgb(0x1F1F1F).into(),
            code_wash: hsla(0.0, 0.0, 0.04, 0.055),
            link: rgb(0x0B57D0).into(),

            inverse: rgb(0x0A0A0B).into(),
            on_inverse: rgb(0xFFFFFF).into(),

            warning: rgb(0x9A6700).into(),
            success: rgb(0x1A7F37).into(),
            favorite: rgb(0xB45309).into(),
            danger: rgb(0xCF222E).into(),
            danger_soft: Hsla::from(rgb(0xCF222E)).opacity(0.10),
        }
    }
}

impl Theme {
    pub fn current(cx: &App) -> Self {
        if cx.has_global::<ActiveLauncherTheme>() {
            cx.global::<ActiveLauncherTheme>().0
        } else {
            Self::dark()
        }
    }

    pub fn dark() -> Self {
        palette::dark()
    }

    pub fn light() -> Self {
        palette::light()
    }

    pub fn warning_soft(&self) -> Hsla {
        self.warning.opacity(if self.is_dark { 0.14 } else { 0.10 })
    }

    pub fn success_soft(&self) -> Hsla {
        self.success.opacity(if self.is_dark { 0.14 } else { 0.10 })
    }

    pub fn danger_border(&self) -> Hsla {
        self.danger.opacity(if self.is_dark { 0.36 } else { 0.28 })
    }

    pub fn warning_border(&self) -> Hsla {
        self.warning.opacity(if self.is_dark { 0.38 } else { 0.30 })
    }

    pub fn success_border(&self) -> Hsla {
        self.success.opacity(if self.is_dark { 0.36 } else { 0.28 })
    }

    /// Flat semantic palette for inline composer tag pills, autocomplete scope
    /// badges, and hover preview badges. Uses tinted fills and 1px hairline
    /// borders with no drop shadows.
    pub fn tag_palette(&self, tone: TagTone) -> TagPalette {
        if self.is_dark {
            let tinted = |base: u32, icon_hex: u32, text_hex: u32| {
                let base: Hsla = rgb(base).into();
                let icon: Hsla = rgb(icon_hex).into();
                let text: Hsla = rgb(text_hex).into();
                TagPalette {
                    bg: base.opacity(0.14),
                    bg_hover: base.opacity(0.22),
                    border: base.opacity(0.28),
                    border_hover: base.opacity(0.48),
                    icon,
                    text,
                    close: icon.opacity(0.55),
                    close_hover: text,
                    close_hover_bg: base.opacity(0.28),
                }
            };
            match tone {
                TagTone::Skill => tinted(0xA78BFA, 0xC4B5FD, 0xEDE9FE),
                TagTone::CommandBuiltin => tinted(0x60A5FA, 0x93C5FD, 0xDBEAFE),
                TagTone::CommandCustom => tinted(0x34D399, 0x6EE7B7, 0xD1FAE5),
                TagTone::Mention => tinted(0x38BDF8, 0x7DD3FC, 0xE0F2FE),
                TagTone::Image => tinted(0xFBBF24, 0xFCD34D, 0xFEF3C7),
                TagTone::Folder => tinted(0xFB923C, 0xFDBA74, 0xFFEDD5),
                TagTone::File => TagPalette {
                    bg: hsla(0.0, 0.0, 1.0, 0.07),
                    bg_hover: hsla(0.0, 0.0, 1.0, 0.12),
                    border: hsla(0.0, 0.0, 1.0, 0.15),
                    border_hover: hsla(0.0, 0.0, 1.0, 0.30),
                    icon: self.text_secondary,
                    text: self.text,
                    close: self.text_ghost,
                    close_hover: self.text,
                    close_hover_bg: hsla(0.0, 0.0, 1.0, 0.14),
                },
                TagTone::Pending => TagPalette {
                    bg: hsla(0.0, 0.0, 1.0, 0.045),
                    bg_hover: hsla(0.0, 0.0, 1.0, 0.085),
                    border: hsla(0.0, 0.0, 1.0, 0.10),
                    border_hover: hsla(0.0, 0.0, 1.0, 0.22),
                    icon: self.text_ghost,
                    text: self.text_secondary,
                    close: self.text_ghost,
                    close_hover: self.text,
                    close_hover_bg: hsla(0.0, 0.0, 1.0, 0.12),
                },
            }
        } else {
            let tinted = |base: u32, icon_hex: u32, text_hex: u32| {
                let base: Hsla = rgb(base).into();
                let icon: Hsla = rgb(icon_hex).into();
                let text: Hsla = rgb(text_hex).into();
                TagPalette {
                    bg: base.opacity(0.09),
                    bg_hover: base.opacity(0.15),
                    border: base.opacity(0.22),
                    border_hover: base.opacity(0.38),
                    icon,
                    text,
                    close: icon.opacity(0.58),
                    close_hover: text,
                    close_hover_bg: base.opacity(0.18),
                }
            };
            match tone {
                TagTone::Skill => tinted(0x7C3AED, 0x7C3AED, 0x5B21B6),
                TagTone::CommandBuiltin => tinted(0x2563EB, 0x2563EB, 0x1D4ED8),
                TagTone::CommandCustom => tinted(0x059669, 0x059669, 0x047857),
                TagTone::Mention => tinted(0x0284C7, 0x0284C7, 0x0369A1),
                TagTone::Image => tinted(0xD97706, 0xD97706, 0x92400E),
                TagTone::Folder => tinted(0xEA580C, 0xEA580C, 0x9A3412),
                TagTone::File => TagPalette {
                    bg: hsla(0.0, 0.0, 0.04, 0.045),
                    bg_hover: hsla(0.0, 0.0, 0.04, 0.085),
                    border: hsla(0.0, 0.0, 0.04, 0.13),
                    border_hover: hsla(0.0, 0.0, 0.04, 0.24),
                    icon: self.text_secondary,
                    text: self.text,
                    close: self.text_ghost,
                    close_hover: self.text,
                    close_hover_bg: hsla(0.0, 0.0, 0.04, 0.10),
                },
                TagTone::Pending => TagPalette {
                    bg: hsla(0.0, 0.0, 0.04, 0.03),
                    bg_hover: hsla(0.0, 0.0, 0.04, 0.065),
                    border: hsla(0.0, 0.0, 0.04, 0.09),
                    border_hover: hsla(0.0, 0.0, 0.04, 0.18),
                    icon: self.text_ghost,
                    text: self.text_secondary,
                    close: self.text_ghost,
                    close_hover: self.text,
                    close_hover_bg: hsla(0.0, 0.0, 0.04, 0.08),
                },
            }
        }
    }
}

/// Semantic color category for composer inline tag pills and scope badges.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TagTone {
    Skill,
    CommandBuiltin,
    CommandCustom,
    Mention,
    Image,
    Folder,
    File,
    Pending,
}

/// Flat surface, hairline border, and ink tokens for one [`TagTone`].
#[derive(Clone, Copy, Debug)]
pub struct TagPalette {
    pub bg: Hsla,
    pub bg_hover: Hsla,
    pub border: Hsla,
    pub border_hover: Hsla,
    pub icon: Hsla,
    pub text: Hsla,
    pub close: Hsla,
    pub close_hover: Hsla,
    pub close_hover_bg: Hsla,
}

#[derive(Clone, Copy)]
struct ActiveLauncherTheme(Theme);

impl Global for ActiveLauncherTheme {}

#[derive(Clone, Copy)]
struct ActiveFontSizes {
    ui: f32,
    code: f32,
}

impl Global for ActiveFontSizes {}

/// Sync Launcher's monochrome macOS palette and typography into
/// `gpui_component::Theme` so every `gpui-kit` widget matches Launcher's exact
/// surface hierarchy, hairline borders, and WCAG AA contrast in both themes.
fn sync_gpui_component_theme(theme: Theme, cx: &mut App) {
    if !cx.has_global::<gpui_component::Theme>() {
        return;
    }
    let mode = if theme.is_dark {
        gpui_component::ThemeMode::Dark
    } else {
        gpui_component::ThemeMode::Light
    };
    let sizes = cx
        .try_global::<ActiveFontSizes>()
        .copied()
        .unwrap_or(ActiveFontSizes {
            ui: launcher_client::persistence::DEFAULT_UI_FONT_SIZE,
            code: launcher_client::persistence::DEFAULT_CODE_FONT_SIZE,
        });
    gpui_component::Theme::change(mode, None, cx);
    gpui_component::Theme::update(cx, |kit| {
        kit.font_family = crate::assets::SANS_FONT_FAMILY.into();
        kit.mono_font_family = crate::assets::MONO_FONT_FAMILY.into();
        kit.font_size = gpui::px(sizes.ui);
        kit.mono_font_size = gpui::px(sizes.code);
        kit.radius = crate::ui::tokens::radius::sm();
        kit.radius_lg = crate::ui::tokens::radius::lg();
        kit.window_radius = gpui::px(10.0);
        kit.shadow = false;

        let c = &mut kit.colors;
        c.background = theme.surface;
        c.foreground = theme.text;
        c.popover = theme.raised;
        c.popover_foreground = theme.text;
        c.border = theme.border_strong;
        c.input = theme.border_strong;
        c.ring = theme.accent;
        c.caret = theme.accent;
        c.selection = theme.selection;

        c.primary = theme.inverse;
        c.primary_foreground = theme.on_inverse;
        c.primary_hover = theme.inverse.opacity(0.9);
        c.primary_active = theme.inverse.opacity(0.8);

        c.secondary = theme.surface;
        c.secondary_foreground = theme.text;
        c.secondary_hover = theme.overlay;
        c.secondary_active = theme.overlay_strong;

        c.button = theme.surface;
        c.button_foreground = theme.text;
        c.button_hover = theme.overlay;
        c.button_active = theme.overlay_strong;

        c.button_primary = c.primary;
        c.button_primary_foreground = c.primary_foreground;
        c.button_primary_hover = c.primary_hover;
        c.button_primary_active = c.primary_active;

        c.button_secondary = c.secondary;
        c.button_secondary_foreground = c.secondary_foreground;
        c.button_secondary_hover = c.secondary_hover;
        c.button_secondary_active = c.secondary_active;

        c.accent = theme.overlay_strong;
        c.accent_foreground = theme.text;
        c.muted = theme.overlay;
        c.muted_foreground = theme.text_secondary;

        c.group_box = theme.inset;
        c.group_box_foreground = theme.text;

        // `gpui-component` scales these solid semantic hues internally (e.g.
        // 0.1 / 0.2 / 0.4 for outlined variants), so keep them opaque here.
        c.danger = theme.danger;
        c.danger_foreground = theme.on_inverse;
        c.danger_hover = theme.danger;
        c.danger_active = theme.danger;
        c.button_danger = theme.danger;
        c.button_danger_foreground = theme.on_inverse;
        c.button_danger_hover = theme.danger;
        c.button_danger_active = theme.danger;

        c.warning = theme.warning;
        c.warning_foreground = theme.on_inverse;
        c.warning_hover = theme.warning;
        c.warning_active = theme.warning;

        c.success = theme.success;
        c.success_foreground = theme.on_inverse;
        c.success_hover = theme.success;
        c.success_active = theme.success;

        c.info = theme.link;
        c.info_foreground = theme.on_inverse;
        c.link = theme.link;
        c.link_hover = theme.link.opacity(0.85);
        c.link_active = theme.link.opacity(0.75);

        // Keep switch track & thumb high-contrast in both light and dark modes.
        c.switch = if theme.is_dark {
            rgb(0x3A3A40).into()
        } else {
            rgb(0xD4D4D8).into()
        };
        c.switch_thumb = theme.on_inverse;

        c.tab_bar = theme.surface;
        c.tab_bar_segmented = theme.inset;
        c.tab = transparent_black();
        c.tab_active = if theme.is_dark {
            theme.raised
        } else {
            theme.surface
        };
        c.tab_foreground = theme.text_secondary;
        c.tab_active_foreground = theme.text;

        c.list = theme.surface;
        c.list_hover = theme.overlay;
        c.list_active = theme.overlay_strong;
        c.list_active_border = theme.border_strong;

        c.progress_bar = theme.gauge;
        c.skeleton = theme.overlay_strong;
        c.overlay = hsla(0.0, 0.0, 0.0, if theme.is_dark { 0.45 } else { 0.25 });
        c.window_border = theme.border_strong;
    });
}

/// Keep both Kit typography settings across theme and appearance changes.
pub fn sync_gpui_component_font_sizes(ui: f32, code: f32, cx: &mut App) {
    let sizes = ActiveFontSizes {
        ui: launcher_client::persistence::sanitized_ui_font_size(ui),
        code: launcher_client::persistence::sanitized_code_font_size(code),
    };
    cx.set_global(sizes);
    if let Some(kit) = cx.try_global::<gpui_component::Theme>() {
        if kit.font_size != gpui::px(sizes.ui) || kit.mono_font_size != gpui::px(sizes.code) {
            gpui_component::Theme::update(cx, |kit| {
                kit.font_size = gpui::px(sizes.ui);
                kit.mono_font_size = gpui::px(sizes.code);
            });
        }
    }
}

/// Publish the resolved palette. [`Theme::current`] reads it back from the
/// global, which is how every view gets its colors.
fn set_active_theme(theme: Theme, cx: &mut App) {
    cx.set_global(ActiveLauncherTheme(theme));
    sync_gpui_component_theme(theme, cx);
}

/// Resolve and publish the startup palette, before any window exists.
pub fn init(cx: &mut App) {
    let system_appearance = cx.window_appearance();
    let theme = if resolves_to_dark(ThemePreference::System, system_appearance) {
        Theme::dark()
    } else {
        Theme::light()
    };
    set_active_theme(theme, cx);
}

pub fn apply_theme_preference(preference: ThemePreference, window: &mut Window, cx: &mut App) {
    crate::platform::set_window_appearance(window, native_override(preference));
    let is_dark = resolves_to_dark(preference, cx.window_appearance());
    set_active_theme(
        if is_dark {
            Theme::dark()
        } else {
            Theme::light()
        },
        cx,
    );
    crate::platform::configure_sidebar_material(window, is_dark);
    window.refresh();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn relative_luminance(color: Hsla) -> f32 {
        let rgba: gpui::Rgba = color.into();
        let linear = |c: f32| {
            if c <= 0.03928 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(rgba.r) + 0.7152 * linear(rgba.g) + 0.0722 * linear(rgba.b)
    }

    fn contrast_ratio(a: Hsla, b: Hsla) -> f32 {
        let l1 = relative_luminance(a);
        let l2 = relative_luminance(b);
        let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
        (hi + 0.05) / (lo + 0.05)
    }

    #[test]
    fn readable_ink_tiers_meet_wcag_aa_on_primary_surfaces() {
        for theme in [Theme::dark(), Theme::light()] {
            for surface in [theme.surface, theme.raised, theme.composer] {
                assert!(contrast_ratio(theme.text, surface) >= 12.0);
                assert!(contrast_ratio(theme.text_secondary, surface) >= 6.0);
                assert!(contrast_ratio(theme.text_tertiary, surface) >= 4.5);
                assert!(contrast_ratio(theme.link, surface) >= 4.5);
            }
        }
    }

    #[test]
    fn surface_hierarchy_is_preserved_in_both_themes() {
        let dark = Theme::dark();
        assert!(relative_luminance(dark.raised) > relative_luminance(dark.surface));
        assert!(relative_luminance(dark.composer) > relative_luminance(dark.surface));
        assert!(relative_luminance(dark.surface) > relative_luminance(dark.inset));

        let light = Theme::light();
        assert_eq!(light.surface, rgb(0xFFFFFF).into());
        assert_eq!(light.raised, rgb(0xFFFFFF).into());
        assert_eq!(light.composer, rgb(0xFFFFFF).into());
        #[cfg(target_os = "macos")]
        assert_eq!(light.sidebar, transparent_black());
        #[cfg(not(target_os = "macos"))]
        assert_eq!(light.sidebar, rgb(0xFAFAFA).into());
        assert_eq!(light.text, rgb(0x1F1F1F).into());
        assert_eq!(light.text_secondary, rgb(0x444746).into());
        assert!(relative_luminance(light.text_secondary) > relative_luminance(light.text));
        assert!(relative_luminance(light.bubble) < relative_luminance(light.surface));
    }

    #[test]
    fn sidebar_states_are_distinct() {
        for theme in [Theme::dark(), Theme::light()] {
            assert!(theme.sidebar_item_hover.a < theme.sidebar_item_background.a);
            assert!(theme.sidebar_item_background.a < theme.sidebar_item_active.a);
        }
    }

    #[test]
    fn chrome_palette_is_monochrome() {
        for theme in [Theme::dark(), Theme::light()] {
            let swatches = [
                theme.accent,
                theme.resize_handle,
                theme.gauge,
                theme.input_border_focus,
                theme.selection,
                theme.code_text,
                theme.code_wash,
            ];
            for swatch in swatches {
                assert!(
                    swatch.s <= 0.12,
                    "expected monochrome chrome swatch, got saturation {}",
                    swatch.s
                );
            }
            assert!(theme.border.a < theme.border_strong.a);
            assert!(theme.border_strong.a < theme.input_border_focus.a);
        }
    }

    #[test]
    fn semantic_tokens_are_chromatic_and_meet_wcag_aa() {
        for theme in [Theme::dark(), Theme::light()] {
            let semantic = [theme.danger, theme.warning, theme.success, theme.favorite];
            for swatch in semantic {
                assert!(
                    swatch.s >= 0.45,
                    "expected chromatic semantic swatch, got saturation {}",
                    swatch.s
                );
                for surface in [theme.surface, theme.raised, theme.composer] {
                    assert!(
                        contrast_ratio(swatch, surface) >= 4.5,
                        "semantic swatch failed WCAG AA contrast ({:.2})",
                        contrast_ratio(swatch, surface)
                    );
                }
            }
        }
    }

    #[gpui::test]
    fn gpui_component_theme_preserves_custom_16px_font_size_across_theme_switches(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_component::init(cx);
            init(cx);
            assert_eq!(
                gpui_component::Theme::global(cx).font_size,
                gpui::px(launcher_client::persistence::DEFAULT_UI_FONT_SIZE)
            );
            sync_gpui_component_font_sizes(16.0, 15.0, cx);
            set_active_theme(Theme::dark(), cx);
            assert_eq!(gpui_component::Theme::global(cx).font_size, gpui::px(16.0));
            assert_eq!(
                gpui_component::Theme::global(cx).mono_font_size,
                gpui::px(15.0)
            );
            set_active_theme(Theme::light(), cx);
            assert_eq!(gpui_component::Theme::global(cx).font_size, gpui::px(16.0));
            assert_eq!(
                gpui_component::Theme::global(cx).mono_font_size,
                gpui::px(15.0)
            );
        });
    }
}
