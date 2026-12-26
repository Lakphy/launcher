use gpui::{
    AnyElement, App, Context, Div, ElementId, Hsla, Img, InteractiveElement, Interactivity,
    ParentElement, Pixels, RenderOnce, ScrollHandle, SharedString, Stateful, StyleRefinement,
    Styled, Svg, Window, div, img, prelude::*, px, svg,
};

pub mod button;
pub mod list_hints;
pub mod menu;
pub mod motion;
pub mod scrollbar;
pub mod segmented;
pub mod sidebar;
pub mod skeleton;
pub mod text_field;
pub mod tokens;
pub mod tooltip;

use crate::model::{ActivityKind, ProviderKind, SessionStatus};
use crate::theme::{Theme, sp};

/// A monochrome icon from the embedded set, tinted via text color. Sized in
/// `sp` so icons keep pace with the chrome text they sit beside when the UI
/// font size setting moves.
pub fn icon(path: &'static str, size: f32, color: Hsla) -> Svg {
    svg()
        .path(path)
        .w(sp(size))
        .h(sp(size))
        .flex_none()
        .text_color(color)
}

/// Kit's loader glyph driven by the per-view pulse clock. Kit's standalone
/// Spinner loops at display rate, which is too costly in a streaming pane.
pub fn spinner(size: f32, color: Hsla) -> AnyElement {
    use gpui_component::{IconName, IconNamed as _};
    motion::spin(
        svg()
            .path(IconName::Loader.path())
            .size(px(size))
            .text_color(color),
    )
}

/// A 1 px horizontal divider backed by `gpui_component::separator::Separator`.
///
/// Establishes a `relative` containing block and explicit 1 px height so the
/// separator's internal line stays in flex flow instead of escaping to an
/// enclosing positioned ancestor.
pub fn h_divider(color: Hsla) -> gpui_component::separator::Separator {
    gpui_component::separator::Separator::horizontal()
        .relative()
        .h(px(1.0))
        .color(color)
}

/// A 1 px vertical divider backed by `gpui_component::separator::Separator`.
pub fn v_divider(color: Hsla) -> gpui_component::separator::Separator {
    gpui_component::separator::Separator::vertical()
        .relative()
        .w(px(1.0))
        .color(color)
}

/// A compact status/metadata tag backed by `gpui_component::tag::Tag`, pinned
/// to Launcher's minimum readable caption scale (`tokens::font::caption()`) so
/// it never drops below 11 pt at Launcher's 14 px rem base, and marked
/// `flex_none` so tight headers cannot crush it.
pub fn tag(bg: Hsla, fg: Hsla, border: Hsla) -> gpui_component::tag::Tag {
    use gpui_component::Sizable as _;
    gpui_component::tag::Tag::custom(bg, fg, border)
        .small()
        .flex_none()
        .text_size(tokens::font::caption())
}

/// A keyboard shortcut chip backed by `gpui_component::kbd::Kbd`, pinned to
/// Launcher's caption scale (`tokens::font::caption()`) for legibility.
pub fn kbd(label: impl Into<SharedString>) -> gpui_component::kbd::Kbd {
    gpui_component::kbd::Kbd::label(label)
        .flex_none()
        .text_size(tokens::font::caption())
}

/// A polychrome file icon rendered as an image so the SVG's authored colors
/// are preserved. GPUI's `svg()` element intentionally renders an alpha mask
/// tinted with one text color.
pub fn file_icon(path: &'static str, size: f32) -> Img {
    img(path).w(sp(size)).h(sp(size)).flex_none()
}

/// A compact ghost icon button sized above macOS's 20 pt hit-target floor,
/// backed by `gpui_component::button::Button`.
pub fn icon_button(
    id: impl Into<ElementId>,
    path: &'static str,
    theme: Theme,
) -> gpui_component::button::Button {
    use gpui_component::Sizable as _;
    use gpui_component::button::ButtonVariants as _;

    gpui_component::button::Button::new(id)
        .ghost()
        .compact()
        .small()
        .rounded(tokens::radius::sm())
        .size(tokens::size::control_sm())
        .p_0()
        .child(icon(path, tokens::size::ICON_SM, theme.text_tertiary))
}

/// Standard macOS 28 × 28 pt toolbar icon button used in window headers and
/// titlebar chrome, backed by `gpui_component::button::Button`.
pub fn toolbar_icon_button(
    id: impl Into<ElementId>,
    path: &'static str,
    theme: Theme,
) -> gpui_component::button::Button {
    use gpui_component::button::ButtonVariants as _;

    gpui_component::button::Button::new(id)
        .ghost()
        .compact()
        .rounded(tokens::radius::sm())
        .size(tokens::size::toolbar_button())
        .p_0()
        .child(icon(path, tokens::size::ICON_MD, theme.text_secondary))
}

/// Keeps a wheel gesture in a nested scrollable while it can consume the
/// delta, then lets it chain to the ancestor at either boundary. Call from an
/// `on_scroll` listener. GPUI's own scroll handler runs first during the
/// bubble phase, so an offset outside the clamped range means this event tried
/// to move past the top or bottom and must keep bubbling. A viewport whose
/// content fits also keeps chaining so short blocks do not dead-zone the page.
/// Stopping propagation skips wheel listeners pushed earlier on the same
/// element, so fold any sibling wheel logic into the listener that calls this.
pub fn contain_scroll(handle: &ScrollHandle, cx: &mut App) {
    if nested_scroll_consumed_delta(handle.offset().y, handle.max_offset().y) {
        cx.stop_propagation();
    }
}

fn nested_scroll_consumed_delta(offset: Pixels, max_offset: Pixels) -> bool {
    max_offset > px(0.5) && offset >= -max_offset && offset <= px(0.0)
}

/// Add conventional mouse and keyboard activation to a focusable element.
pub trait ActivationExt: Sized {
    fn on_activation<E>(
        self,
        cx: &mut Context<E>,
        activate: impl Fn(&mut E, &mut Window, &mut Context<E>) + 'static,
    ) -> Self
    where
        E: 'static;
}

impl ActivationExt for Stateful<Div> {
    fn on_activation<E>(
        self,
        cx: &mut Context<E>,
        activate: impl Fn(&mut E, &mut Window, &mut Context<E>) + 'static,
    ) -> Self
    where
        E: 'static,
    {
        // GPUI delivers a keyboard ClickEvent on key-up. Calling the action
        // on key-down as well toggles twice and steals nested button presses.
        self.on_click(cx.listener(move |this, _, window, cx| {
            activate(this, window, cx);
            cx.stop_propagation();
        }))
    }
}

impl ActivationExt for gpui_component::button::Button {
    fn on_activation<E>(
        self,
        cx: &mut Context<E>,
        activate: impl Fn(&mut E, &mut Window, &mut Context<E>) + 'static,
    ) -> Self
    where
        E: 'static,
    {
        self.on_click(cx.listener(move |this, _, window, cx| {
            activate(this, window, cx);
            cx.stop_propagation();
        }))
    }
}

/// The shared pill switch used by settings and automation forms, backed by
/// `gpui_component::switch::Switch` with spring thumb travel, keyboard
/// Enter/Space activation, focus ring, and AccessKit `Role::Switch`.
pub fn toggle_switch<E>(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    on: bool,
    disabled: bool,
    _theme: Theme,
    cx: &mut Context<E>,
    activate: impl Fn(&mut E, &mut Window, &mut Context<E>) + 'static,
) -> gpui_component::switch::Switch
where
    E: 'static,
{
    use gpui_component::Disableable as _;
    let switch = gpui_component::switch::Switch::new(id)
        .accessibility_label(label)
        .checked(on)
        .disabled(disabled);
    if disabled {
        switch
    } else {
        switch.on_change(cx.listener(move |this, _, window, cx| {
            activate(this, window, cx);
        }))
    }
}

/// Authentic brand ink for providers whose marks are single-color, or a
/// representative chart/accent hue for polychrome brands. Pure monochrome
/// brands (OpenAI, Cursor, Grok, OpenCode) adapt to dark/light foreground ink.
pub fn provider_color(theme: &Theme, provider: ProviderKind) -> Hsla {
    match provider {
        ProviderKind::Claude => gpui::rgb(0xD97757).into(),
        ProviderKind::DeepSeek => gpui::rgb(if theme.is_dark { 0x5B7BFF } else { 0x4D6BFE }).into(),
        ProviderKind::Amp => gpui::rgb(0xF34E3F).into(),
        ProviderKind::Antigravity => {
            gpui::rgb(if theme.is_dark { 0x60A5FA } else { 0x2563EB }).into()
        }
        ProviderKind::Kimi => gpui::rgb(if theme.is_dark { 0x3B9BFF } else { 0x027AFF }).into(),
        ProviderKind::OhMyPi => gpui::rgb(if theme.is_dark { 0xC084FC } else { 0x9333EA }).into(),
        ProviderKind::Codex
        | ProviderKind::Cursor
        | ProviderKind::Fx
        | ProviderKind::OpenCode
        | ProviderKind::Grok
        | ProviderKind::Pi => theme.text,
    }
}

/// Recognizable provider marks, matching the model picker vocabulary.
pub fn provider_icon(provider: ProviderKind) -> &'static str {
    match provider {
        ProviderKind::Amp => "icons/provider-amp.svg",
        ProviderKind::Antigravity => "icons/provider-antigravity.svg",
        ProviderKind::Claude => "icons/provider-claude.svg",
        ProviderKind::Codex => "icons/provider-openai.svg",
        ProviderKind::Cursor => "icons/provider-cursor.svg",
        ProviderKind::DeepSeek => "icons/provider-deepseek.svg",
        ProviderKind::Fx => "icons/provider-fx.svg",
        ProviderKind::OpenCode => "icons/provider-opencode.svg",
        ProviderKind::Grok => "icons/provider-grok.svg",
        ProviderKind::Kimi => "icons/provider-kimi.svg",
        ProviderKind::OhMyPi => "icons/provider-ohmypi.svg",
        ProviderKind::Pi => "icons/provider-pi.svg",
    }
}

/// Polychrome SVG asset path for providers whose official mark contains
/// gradients or multiple colors. Rendered via `img()` so GPUI preserves the
/// SVG's authored palette instead of flattening it into a monochrome mask.
pub fn provider_polychrome_icon(provider: ProviderKind, is_dark: bool) -> Option<&'static str> {
    match provider {
        ProviderKind::Antigravity => Some("icons/provider-antigravity-color.svg"),
        ProviderKind::OhMyPi => Some("icons/provider-ohmypi.svg"),
        ProviderKind::Kimi => Some(if is_dark {
            "icons/provider-kimi-dark.svg"
        } else {
            "icons/provider-kimi-light.svg"
        }),
        _ => None,
    }
}

/// A provider mark rendered in its authentic brand colors (polychrome `img()`
/// for multi-color/gradient brands, brand-tinted or theme-adaptive `svg()` for
/// single-color brands).
pub fn provider_brand_mark(provider: ProviderKind, size: f32, opacity: f32, theme: &Theme) -> Div {
    let container = div()
        .w(sp(size))
        .h(sp(size))
        .flex_none()
        .flex()
        .items_center()
        .justify_center();
    if let Some(path) = provider_polychrome_icon(provider, theme.is_dark) {
        container.child(
            img(path)
                .w(sp(size))
                .h(sp(size))
                .flex_none()
                .when(opacity < 0.999, |el| el.opacity(opacity)),
        )
    } else {
        container.child(icon(
            provider_icon(provider),
            size,
            provider_color(theme, provider).opacity(opacity),
        ))
    }
}

/// Recognized model-family brands for rendering authentic model icons in
/// multi-model pickers, composer triggers, and model catalogs.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ModelBrand {
    Gemini,
    Claude,
    OpenAI,
    DeepSeek,
    Grok,
    Kimi,
    Qwen,
    Glm,
    MiniMax,
    Meta,
    Mistral,
    Copilot,
}

impl ModelBrand {
    pub fn detect(
        model_id: Option<&str>,
        model_name: Option<&str>,
        sub_provider: Option<&str>,
    ) -> Option<Self> {
        let model_haystack = [model_id, model_name]
            .into_iter()
            .flatten()
            .map(str::to_ascii_lowercase)
            .collect::<Vec<_>>()
            .join(" ");

        if let Some(brand) = Self::detect_from_model_text(&model_haystack) {
            return Some(brand);
        }

        let sub = sub_provider?.trim().to_ascii_lowercase();
        Self::detect_from_sub_provider(&sub)
    }

    fn detect_from_model_text(text: &str) -> Option<Self> {
        if text.is_empty() {
            return None;
        }
        // Check concrete model families before generic aggregator prefixes
        // (e.g. "github-copilot/gpt-5.6" or "openrouter/anthropic/claude").
        if text.contains("claude") {
            return Some(Self::Claude);
        }
        if text.contains("gemini") || text.contains("gemma") {
            return Some(Self::Gemini);
        }
        if text.contains("deepseek") {
            return Some(Self::DeepSeek);
        }
        if text.contains("grok") {
            return Some(Self::Grok);
        }
        if text.contains("kimi") || text.contains("moonshot") {
            return Some(Self::Kimi);
        }
        if text.contains("qwen") || text.contains("qwq") {
            return Some(Self::Qwen);
        }
        if text.contains("glm") || text.contains("chatglm") {
            return Some(Self::Glm);
        }
        if text.contains("minimax") || text.contains("abab") {
            return Some(Self::MiniMax);
        }
        if text.contains("llama") {
            return Some(Self::Meta);
        }
        if text.contains("mistral")
            || text.contains("mixtral")
            || text.contains("codestral")
            || text.contains("devstral")
            || text.contains("pixtral")
            || text.contains("ministral")
        {
            return Some(Self::Mistral);
        }
        if text.contains("gpt")
            || text.contains("chatgpt")
            || text.contains("codex")
            || has_openai_o_series_token(text)
        {
            return Some(Self::OpenAI);
        }
        None
    }

    fn detect_from_sub_provider(sub: &str) -> Option<Self> {
        if sub.is_empty() {
            return None;
        }
        if sub.contains("anthropic") || sub.contains("claude") {
            Some(Self::Claude)
        } else if sub.contains("google") || sub.contains("gemini") || sub.contains("vertex") {
            Some(Self::Gemini)
        } else if sub.contains("openai") {
            Some(Self::OpenAI)
        } else if sub.contains("deepseek") {
            Some(Self::DeepSeek)
        } else if sub.contains("xai") || sub.contains("x-ai") || sub.contains("grok") {
            Some(Self::Grok)
        } else if sub.contains("moonshot") || sub.contains("kimi") {
            Some(Self::Kimi)
        } else if sub.contains("qwen") || sub.contains("alibaba") || sub.contains("dashscope") {
            Some(Self::Qwen)
        } else if sub.contains("zhipu")
            || sub.contains("bigmodel")
            || sub.contains("glm")
            || sub == "z.ai"
            || sub == "zai"
        {
            Some(Self::Glm)
        } else if sub.contains("minimax") {
            Some(Self::MiniMax)
        } else if sub.contains("meta") || sub.contains("llama") {
            Some(Self::Meta)
        } else if sub.contains("mistral") {
            Some(Self::Mistral)
        } else if sub.contains("copilot") {
            Some(Self::Copilot)
        } else {
            None
        }
    }
}

fn has_openai_o_series_token(text: &str) -> bool {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|token| matches!(token, "o1" | "o3" | "o4"))
}

/// Render an authentic brand mark for a specific model family.
pub fn brand_mark(brand: ModelBrand, size: f32, opacity: f32, theme: &Theme) -> Div {
    let container = div()
        .w(sp(size))
        .h(sp(size))
        .flex_none()
        .flex()
        .items_center()
        .justify_center();
    match brand {
        ModelBrand::Gemini => container.child(
            img("icons/models/gemini.svg")
                .w(sp(size))
                .h(sp(size))
                .flex_none()
                .when(opacity < 0.999, |el| el.opacity(opacity)),
        ),
        ModelBrand::Claude => container.child(icon(
            "icons/provider-claude.svg",
            size,
            provider_color(theme, ProviderKind::Claude).opacity(opacity),
        )),
        ModelBrand::OpenAI => container.child(icon(
            "icons/provider-openai.svg",
            size,
            theme.text.opacity(opacity),
        )),
        ModelBrand::DeepSeek => container.child(icon(
            "icons/provider-deepseek.svg",
            size,
            provider_color(theme, ProviderKind::DeepSeek).opacity(opacity),
        )),
        ModelBrand::Grok => container.child(icon(
            "icons/provider-grok.svg",
            size,
            theme.text.opacity(opacity),
        )),
        ModelBrand::Kimi => provider_brand_mark(ProviderKind::Kimi, size, opacity, theme),
        ModelBrand::Qwen => container.child(
            img("icons/models/qwen.svg")
                .w(sp(size))
                .h(sp(size))
                .flex_none()
                .when(opacity < 0.999, |el| el.opacity(opacity)),
        ),
        ModelBrand::Glm => container.child(
            img("icons/models/glm.svg")
                .w(sp(size))
                .h(sp(size))
                .flex_none()
                .when(opacity < 0.999, |el| el.opacity(opacity)),
        ),
        ModelBrand::MiniMax => container.child(
            img("icons/models/minimax.svg")
                .w(sp(size))
                .h(sp(size))
                .flex_none()
                .when(opacity < 0.999, |el| el.opacity(opacity)),
        ),
        ModelBrand::Meta => container.child(
            img("icons/models/meta.svg")
                .w(sp(size))
                .h(sp(size))
                .flex_none()
                .when(opacity < 0.999, |el| el.opacity(opacity)),
        ),
        ModelBrand::Mistral => container.child(
            img("icons/models/mistral.svg")
                .w(sp(size))
                .h(sp(size))
                .flex_none()
                .when(opacity < 0.999, |el| el.opacity(opacity)),
        ),
        ModelBrand::Copilot => container.child(icon(
            "icons/models/copilot.svg",
            size,
            theme.text.opacity(opacity),
        )),
    }
}

/// Render a model's authentic family brand mark when recognized, falling back
/// to its hosting provider's brand mark.
pub fn model_brand_mark(
    provider: ProviderKind,
    model_id: Option<&str>,
    model_name: Option<&str>,
    sub_provider: Option<&str>,
    size: f32,
    opacity: f32,
    theme: &Theme,
) -> Div {
    if let Some(brand) = ModelBrand::detect(model_id, model_name, sub_provider) {
        brand_mark(brand, size, opacity, theme)
    } else {
        provider_brand_mark(provider, size, opacity, theme)
    }
}

pub fn status_color(theme: &Theme, status: SessionStatus) -> Hsla {
    match status {
        SessionStatus::Idle => theme.text_ghost,
        SessionStatus::Connecting | SessionStatus::Working => theme.accent,
        SessionStatus::Background => theme.text_secondary,
        SessionStatus::Waiting => theme.warning,
        SessionStatus::Failed => theme.danger,
    }
}

pub fn activity_icon(kind: ActivityKind) -> &'static str {
    match kind {
        ActivityKind::Reasoning => "icons/sparkle.svg",
        ActivityKind::Command => "icons/terminal.svg",
        ActivityKind::FileChange => "icons/pencil.svg",
        ActivityKind::FileRead => "icons/file.svg",
        ActivityKind::FileSearch => "icons/search.svg",
        ActivityKind::FileList => "icons/folder.svg",
        ActivityKind::Search => "icons/search.svg",
        ActivityKind::Plan => "icons/list.svg",
        ActivityKind::Tool => "icons/wrench.svg",
    }
}

pub fn activity_noun(kind: ActivityKind) -> (String, String) {
    match kind {
        ActivityKind::Reasoning => (tr!("activity.thought"), tr!("activity.thoughts")),
        ActivityKind::Command => (tr!("activity.command"), tr!("activity.commands")),
        ActivityKind::FileChange => (tr!("activity.file_edit"), tr!("activity.file_edits")),
        ActivityKind::FileRead => (tr!("activity.file_read"), tr!("activity.file_reads")),
        ActivityKind::FileSearch => (tr!("activity.file_search"), tr!("activity.file_searches")),
        ActivityKind::FileList => (tr!("activity.file_list"), tr!("activity.file_lists")),
        ActivityKind::Search => (tr!("activity.search"), tr!("activity.searches")),
        ActivityKind::Plan => (tr!("activity.plan_step"), tr!("activity.plan_steps")),
        ActivityKind::Tool => (tr!("activity.tool_call"), tr!("activity.tool_calls")),
    }
}

/// A compact chip used as a dropdown-menu trigger. `selected` is driven by the
/// menu's open state and renders as a soft fill.
#[derive(IntoElement)]
pub struct MenuChip {
    base: Stateful<Div>,
    icon: Option<(&'static str, Hsla)>,
    leading: Option<AnyElement>,
    label: SharedString,
    caret: bool,
    selected: bool,
    disabled: bool,
    height: Option<Pixels>,
    background: Option<Hsla>,
}

impl MenuChip {
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            base: div().id(id),
            icon: None,
            leading: None,
            label: SharedString::default(),
            caret: true,
            selected: false,
            disabled: false,
            height: None,
            background: None,
        }
    }

    /// Override the chip's fixed height, for rows whose controls share a
    /// different one.
    pub fn height(mut self, height: Pixels) -> Self {
        self.height = Some(height);
        self
    }

    pub fn background(mut self, background: Hsla) -> Self {
        self.background = Some(background);
        self
    }

    pub fn icon(mut self, path: &'static str, color: Hsla) -> Self {
        self.icon = Some((path, color));
        self.leading = None;
        self
    }

    pub fn leading(mut self, element: impl IntoElement) -> Self {
        self.leading = Some(element.into_any_element());
        self.icon = None;
        self
    }

    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.label = label.into();
        self
    }

    pub fn caret(mut self, caret: bool) -> Self {
        self.caret = caret;
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// Soft fill marking the chip as the open menu's trigger.
    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }
}

impl Styled for MenuChip {
    fn style(&mut self) -> &mut StyleRefinement {
        self.base.style()
    }
}

impl InteractiveElement for MenuChip {
    fn interactivity(&mut self) -> &mut Interactivity {
        self.base.interactivity()
    }
}

impl ParentElement for MenuChip {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.base.extend(elements);
    }
}

impl RenderOnce for MenuChip {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = Theme::current(cx);
        self.base
            .role(gpui::Role::Button)
            .aria_label(self.label.clone())
            .aria_expanded(self.selected)
            .h(self.height.unwrap_or(tokens::size::control_md()))
            .px(px(6.0))
            .rounded(tokens::radius::sm())
            .border_1()
            .border_color(gpui::transparent_black())
            .flex()
            .items_center()
            .gap(px(6.0))
            .text_size(tokens::font::subhead())
            .line_height(tokens::font::subhead_line())
            .focus_visible(|style| style.border_color(theme.accent))
            .when_some(self.background, |element, bg| element.bg(bg))
            .when(self.selected, |element| element.bg(theme.overlay_strong))
            .when(!self.disabled, |element| {
                element
                    .cursor_pointer()
                    .hover(|element| element.bg(theme.overlay))
            })
            .when(self.disabled, |element| {
                element.cursor_default().opacity(0.65)
            })
            .when_some(self.leading, |element, leading| element.child(leading))
            .when_some(self.icon, |element, (path, color)| {
                element.child(icon(path, tokens::size::ICON_SM, color))
            })
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(if self.selected {
                        theme.text
                    } else {
                        theme.text_secondary
                    })
                    .child(self.label),
            )
            .when(self.caret, |element| {
                element.child(icon(
                    "icons/chevron-down.svg",
                    tokens::size::ICON_XS,
                    theme.text_tertiary,
                ))
            })
    }
}

/// The name and the clear button share one outline, but have independent
/// hit targets. Only the name should participate in the popover's mouse-down
/// toggle and outside-click exemption.
pub fn project_pill(
    name: SharedString,
    handle: &menu::ContextMenuHandle,
    theme: &Theme,
    clear: gpui_component::button::Button,
    with_picker: impl FnOnce(Stateful<Div>) -> AnyElement,
) -> Div {
    let open = handle.is_open();
    let trigger = div()
        .id("empty-state-project")
        .role(gpui::Role::Button)
        .aria_label(name.clone())
        .aria_expanded(open)
        .min_w_0()
        .h_full()
        .pl(px(10.0))
        .pr(tokens::space::xs())
        .rounded_full()
        .border_1()
        .border_color(gpui::transparent_black())
        .focus_visible(|style| style.border_color(theme.accent))
        .flex()
        .items_center()
        .gap(px(6.0))
        .cursor_pointer()
        .when(!open, |element| {
            element.tooltip(tooltip::Tooltip::text(name.clone()))
        })
        .child(icon(
            "icons/folder.svg",
            tokens::size::ICON_LG,
            theme.text_secondary,
        ))
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(sp(18.0))
                .line_height(tokens::font::title_line())
                .child(name),
        );

    div()
        .tab_index(0)
        .tab_group()
        .tab_stop(false)
        .min_w(px(90.0))
        .max_w(px(320.0))
        .h(sp(tokens::size::CONTROL_LG))
        .min_h(tokens::size::control_md())
        .pr(tokens::space::xs())
        .flex()
        .items_center()
        .rounded_full()
        .border_1()
        .border_color(if open {
            theme.border_strong
        } else {
            theme.border
        })
        .bg(if open {
            theme.overlay_strong
        } else {
            theme.overlay
        })
        .hover(|style| style.bg(theme.overlay_strong))
        .relative()
        .child(handle.anchor_bounds_probe())
        .child(with_picker(trigger))
        .child(clear.tab_index(1).flex_none().rounded(px(9999.0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn keyboard_clicks_belong_to_the_control_that_was_pressed(cx: &mut gpui::TestAppContext) {
        struct Controls {
            parent: gpui::FocusHandle,
            child: gpui::FocusHandle,
            counts: [usize; 2],
        }
        impl gpui::Render for Controls {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let theme = Theme::current(cx);
                div()
                    .id("parent")
                    .track_focus(&self.parent)
                    .on_activation(cx, |this, _, _| this.counts[0] += 1)
                    .child(
                        icon_button("child", "icons/x.svg", theme)
                            .track_focus(&self.child)
                            .tooltip("Remove")
                            .on_activation(cx, |this, _, _| this.counts[1] += 1),
                    )
                    .child(
                        button::button(
                            "disabled",
                            button::ButtonVariant::Ghost,
                            button::ButtonSize::Sm,
                            true,
                            &theme,
                        )
                        .label("Disabled")
                        .on_activation(cx, |_, _, _| panic!("disabled action")),
                    )
            }
        }
        cx.update(gpui_component::init);
        let (controls, cx) = cx.add_window_view(|_, cx| Controls {
            parent: cx.focus_handle().tab_stop(true),
            child: cx.focus_handle().tab_stop(true),
            counts: [0; 2],
        });
        cx.run_until_parked();
        let (parent, child) = cx.read_entity(&controls, |this, _| {
            (this.parent.clone(), this.child.clone())
        });
        cx.update(|window, cx| window.focus(&parent, cx));
        for (focus, expected) in [(&parent, [2, 0]), (&child, [2, 2])] {
            cx.update(|window, cx| window.focus(focus, cx));
            for key in ["enter", "space", "shift-enter", "shift-space"] {
                cx.simulate_keystrokes(key);
                cx.simulate_event(gpui::KeyUpEvent {
                    keystroke: gpui::Keystroke::parse(key).unwrap(),
                });
            }
            cx.read_entity(&controls, |this, _| assert_eq!(this.counts, expected));
        }
        cx.simulate_keystrokes("enter");
        cx.update(|window, cx| window.focus(&parent, cx));
        cx.simulate_event(gpui::KeyUpEvent {
            keystroke: gpui::Keystroke::parse("enter").unwrap(),
        });
        cx.read_entity(&controls, |this, _| assert_eq!(this.counts, [2, 2]));
    }

    #[gpui::test]
    fn named_controls_expose_their_current_labels_to_accesskit(cx: &mut gpui::TestAppContext) {
        struct Controls(&'static str);
        impl gpui::Render for Controls {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let theme = Theme::current(cx);
                div()
                    .child(toggle_switch(
                        "toggle",
                        self.0,
                        true,
                        false,
                        theme,
                        cx,
                        |_, _, _| {},
                    ))
                    .child(icon_button("clear", "icons/x.svg", theme).tooltip("Clear search"))
            }
        }
        cx.update(gpui_component::init);
        let (controls, cx) = cx.add_window_view(|_, _| Controls("Sound"));
        cx.simulate_accessibility_activation();
        for label in ["Sound", "声音"] {
            cx.update(|_, cx| {
                controls.update(cx, |this, cx| {
                    this.0 = label;
                    cx.notify();
                })
            });
            cx.run_until_parked();
            let tree = cx
                .update(|window, _| window.debug_a11y_tree_json())
                .unwrap();
            let tree: serde_json::Value = serde_json::from_str(&tree).unwrap();
            let nodes = tree["nodes"].as_object().unwrap();
            for (id, name) in [("toggle", label), ("clear", "Clear search")] {
                let id = format!("Name({id:?})");
                let node = nodes
                    .values()
                    .find(|node| node["element_id"] == id)
                    .unwrap();
                assert_eq!(node["aria"]["label"], name);
            }
        }
    }

    #[gpui::test]
    fn project_pill_keeps_clear_outside_the_picker_trigger(cx: &mut gpui::TestAppContext) {
        use super::menu::{ContextMenuHandle, MenuAlign, popover};
        use gpui::{FocusHandle, Modifiers, Render};
        use std::{cell::Cell, rc::Rc};

        struct Pill {
            menu: ContextMenuHandle,
            clear_focus: FocusHandle,
            clears: Rc<Cell<usize>>,
        }
        impl Render for Pill {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let theme = Theme::current(cx);
                let clear = icon_button("clear", "icons/x.svg", theme)
                    .debug_selector(|| "clear".into())
                    .track_focus(&self.clear_focus)
                    .on_activation(cx, |this, _, _| this.clears.set(this.clears.get() + 1));
                div().w(px(160.0)).flex().child(project_pill(
                    "a-project-with-an-extra-long-name".into(),
                    &self.menu,
                    &theme,
                    clear,
                    |trigger| {
                        popover(
                            trigger.debug_selector(|| "name".into()),
                            &self.menu,
                            MenuAlign::BelowCenter,
                            |_, _, _| {
                                div()
                                    .debug_selector(|| "picker".into())
                                    .w(px(120.0))
                                    .h(px(100.0))
                                    .into_any_element()
                            },
                        )
                    },
                ))
            }
        }

        cx.update(gpui_component::init);
        let menu = cx.update(ContextMenuHandle::new);
        let clear_focus = cx.update(|cx| cx.focus_handle());
        let clears = Rc::new(Cell::new(0));
        let (_view, cx) = cx.add_window_view(|_, _| Pill {
            menu: menu.clone(),
            clear_focus: clear_focus.clone(),
            clears: clears.clone(),
        });
        cx.run_until_parked();
        let name = cx.debug_bounds("name").unwrap();
        let clear = cx.debug_bounds("clear").unwrap();
        assert!(name.right() <= clear.left() && clear.right() <= px(160.0));
        cx.simulate_click(name.center(), Modifiers::none());
        assert!(menu.is_open());
        cx.run_until_parked();
        // The panel centers on the complete 160pt pill, including the ×.
        assert_eq!(cx.debug_bounds("picker").unwrap().center().x, px(80.0));
        assert_eq!(clears.get(), 0);
        for count in 1..=2 {
            cx.simulate_click(clear.center(), Modifiers::none());
            assert!(!menu.is_open());
            assert_eq!(clears.get(), count);
        }
        cx.update(|window, cx| window.focus(&clear_focus, cx));
        cx.simulate_keystrokes("space");
        cx.simulate_event(gpui::KeyUpEvent {
            keystroke: gpui::Keystroke::parse("space").unwrap(),
        });
        assert!(!menu.is_open());
        assert_eq!(clears.get(), 3);
    }

    #[gpui::test]
    fn dividers_stay_in_flex_flow_with_one_pixel_thickness(cx: &mut gpui::TestAppContext) {
        use gpui::{Context, Render, point, size};

        struct DividerHarness;

        impl Render for DividerHarness {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let theme = Theme::current(cx);
                div()
                    .relative()
                    .w(px(200.0))
                    .h(px(120.0))
                    .flex()
                    .flex_col()
                    .child(div().h(px(40.0)).w_full())
                    .child(h_divider(theme.border).mx(px(10.0)))
                    .child(
                        div()
                            .h(px(30.0))
                            .flex()
                            .items_center()
                            .child(div().w(px(50.0)).h_full())
                            .child(v_divider(theme.border).h(px(16.0))),
                    )
            }
        }

        cx.update(gpui_component::init);
        let (view, cx) = cx.add_window_view(|_, _| DividerHarness);
        cx.draw(
            point(px(0.0), px(0.0)),
            size(px(200.0), px(120.0)),
            |_, _| view.clone().into_any_element(),
        );
        let (scale, quads) = cx.update(|window, _| {
            (
                window.scale_factor(),
                window
                    .painted_quads()
                    .iter()
                    .map(|quad| quad.bounds)
                    .collect::<Vec<_>>(),
            )
        });
        let spx = |v: f32| px(v).scale(scale);
        assert!(
            quads.iter().any(|b| {
                b.origin.x == spx(10.0)
                    && b.origin.y == spx(40.0)
                    && b.size.width == spx(180.0)
                    && b.size.height == spx(1.0)
            }),
            "expected horizontal divider quad at (10, 40) 180x1, got {quads:?}"
        );
        assert!(
            quads.iter().any(|b| {
                b.origin.x == spx(50.0)
                    && b.origin.y == spx(48.0)
                    && b.size.width == spx(1.0)
                    && b.size.height == spx(16.0)
            }),
            "expected vertical divider quad at (50, 48) 1x16, got {quads:?}"
        );
    }

    #[test]
    fn nested_scroll_chains_only_after_reaching_a_boundary() {
        let max_offset = px(100.0);

        assert!(nested_scroll_consumed_delta(px(0.0), max_offset));
        assert!(nested_scroll_consumed_delta(px(-50.0), max_offset));
        assert!(nested_scroll_consumed_delta(px(-100.0), max_offset));
        assert!(!nested_scroll_consumed_delta(px(1.0), max_offset));
        assert!(!nested_scroll_consumed_delta(px(-101.0), max_offset));
        assert!(!nested_scroll_consumed_delta(px(0.0), px(0.0)));
    }

    #[test]
    fn every_referenced_icon_is_embedded() {
        use crate::assets::Assets;
        use crate::model::{ActivityKind, ProviderKind};
        use gpui::AssetSource;

        let mut paths = vec![
            "icons/panel-left.svg",
            "icons/minus.svg",
            "icons/plus.svg",
            "icons/arrow-left.svg",
            "icons/arrow-right.svg",
            "icons/arrow-up.svg",
            "icons/stop.svg",
            "icons/check.svg",
            "icons/copy.svg",
            "icons/fork.svg",
            "icons/git-branch.svg",
            "icons/chart-column.svg",
            "icons/chart-quota.svg",
            "icons/chevron-down.svg",
            "icons/chevron-right.svg",
            "icons/chevron-up.svg",
            "icons/chevrons-up-down.svg",
            "icons/folder.svg",
            "icons/folder-new.svg",
            "icons/laptop.svg",
            "icons/file-diff.svg",
            "icons/globe.svg",
            "icons/hourglass.svg",
            "icons/alert.svg",
            "icons/lock.svg",
            "icons/lock-open.svg",
            "icons/star.svg",
            "icons/star-filled.svg",
            "icons/sparkle.svg",
            "icons/zap.svg",
            "icons/panel-right.svg",
            "icons/layout-grid.svg",
            "icons/cloud-download.svg",
            "icons/download.svg",
            "icons/x.svg",
            "icons/bot.svg",
            "icons/terminal-square.svg",
            "icons/rotate-cw.svg",
            "icons/trash.svg",
            "icons/eraser.svg",
            "icons/pin.svg",
            "icons/power.svg",
        ];
        for provider in ProviderKind::ALL {
            paths.push(provider_icon(provider));
            if let Some(path) = provider_polychrome_icon(provider, false) {
                paths.push(path);
            }
            if let Some(path) = provider_polychrome_icon(provider, true) {
                paths.push(path);
            }
        }
        paths.extend([
            "icons/models/copilot.svg",
            "icons/models/gemini.svg",
            "icons/models/glm.svg",
            "icons/models/meta.svg",
            "icons/models/minimax.svg",
            "icons/models/mistral.svg",
            "icons/models/qwen.svg",
        ]);
        for kind in [
            ActivityKind::Reasoning,
            ActivityKind::Command,
            ActivityKind::FileChange,
            ActivityKind::FileRead,
            ActivityKind::FileSearch,
            ActivityKind::FileList,
            ActivityKind::Search,
            ActivityKind::Plan,
            ActivityKind::Tool,
        ] {
            paths.push(activity_icon(kind));
        }
        for path in paths {
            assert!(
                Assets.load(path).unwrap().is_some(),
                "missing embedded icon: {path}"
            );
        }
    }

    #[test]
    fn model_brand_detection_matches_direct_and_proxied_models() {
        assert_eq!(
            ModelBrand::detect(Some("gemini-4-neon-high"), Some("Gemini 4 Neon"), None),
            Some(ModelBrand::Gemini)
        );
        assert_eq!(
            ModelBrand::detect(
                Some("openrouter/anthropic/claude-sonnet-4-6"),
                Some("Claude Sonnet 4.6"),
                Some("OpenRouter")
            ),
            Some(ModelBrand::Claude)
        );
        assert_eq!(
            ModelBrand::detect(
                Some("github-copilot/gpt-5.6-terra"),
                Some("GPT-5.6-Terra"),
                Some("Github Copilot")
            ),
            Some(ModelBrand::OpenAI)
        );
        assert_eq!(
            ModelBrand::detect(Some("o3-mini"), Some("o3-mini"), None),
            Some(ModelBrand::OpenAI)
        );
        assert_eq!(
            ModelBrand::detect(Some("deepseek-r1"), None, None),
            Some(ModelBrand::DeepSeek)
        );
        assert_eq!(
            ModelBrand::detect(Some("qwen3-coder-plus"), None, None),
            Some(ModelBrand::Qwen)
        );
        assert_eq!(
            ModelBrand::detect(Some("glm-4.7"), None, Some("Zhipu")),
            Some(ModelBrand::Glm)
        );
        assert_eq!(
            ModelBrand::detect(Some("minimax-m2"), None, None),
            Some(ModelBrand::MiniMax)
        );
        assert_eq!(
            ModelBrand::detect(Some("kimi-k2.5"), None, Some("Moonshot")),
            Some(ModelBrand::Kimi)
        );
        assert_eq!(
            ModelBrand::detect(Some("devstral-small"), None, None),
            Some(ModelBrand::Mistral)
        );
        assert_eq!(ModelBrand::detect(Some("auto"), Some("Auto"), None), None);
    }
}
