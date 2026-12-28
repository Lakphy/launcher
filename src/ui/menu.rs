//! Context menus and dropdown menus.
//!
//! Both share one card and one dismissal model; they differ only in where they
//! anchor — a context menu at the pointer, a dropdown under its trigger.
//!
//! A menu is built lazily: the item list is only constructed once the menu
//! actually opens, and while closed the wrapper contributes one `Rc<Cell>` read
//! and no children. The open menu renders through `deferred(anchored(..))` so it
//! escapes its row's clipping and paints above every sibling.
//!
//! Dismissal follows Zed's own context menus:
//!
//! - **Click outside** uses `on_mouse_down_out`, which tests the card's own
//!   hitbox during the capture phase. An occluding full-window backdrop would
//!   also work but has to guess the window size and swallows hover elsewhere.
//!   A left click on the trigger is exempt — capture runs before the trigger's
//!   bubble-phase toggle, so closing here would make the toggle see a closed
//!   menu and reopen it.
//! - **Escape** is an action bound in the menu's own key context, so it beats
//!   the transcript's `escape` binding instead of also cancelling the turn.
//! - **Focus** is taken two frames after opening, once the deferred card
//!   is present in the dispatch tree and can receive keystrokes.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gpui::{
    AnyElement, App, Bounds, Display, Element, ElementId, FocusHandle, FontWeight, GlobalElementId,
    InspectorElementId, InteractiveElement, IntoElement, KeyDownEvent, LayoutId, MouseButton,
    MouseDownEvent, ParentElement, Pixels, Point, Position, RenderOnce, SharedString, Size,
    StatefulInteractiveElement, Style, Styled, Window, actions, anchored, canvas, deferred, div,
    prelude::FluentBuilder, px,
};

actions!(
    launcher_menu,
    [
        DismissMenu,
        SelectNextEntry,
        SelectPreviousEntry,
        SelectNextTab,
        SelectPreviousTab,
        ConfirmEntry,
        UpdatePickerClient,
        RestartPickerProvider,
        RefreshPickerModels,
        TogglePickerFavorite
    ]
);

/// Key context the open menu declares, and the scope its bindings live in.
const MENU_CONTEXT: &str = "LauncherMenu";

/// Vertical gap between a trigger and its anchored card.
const TRIGGER_GAP: f32 = 4.0;

/// A text field inside an open panel, such as a picker's filter box.
///
/// The field holds real focus the whole time — the list's selection is drawn,
/// never focused, which is how Zed's picker works. So the list's keys have to
/// be claimed from under the focused field, and only a binding can do that:
/// `enter`, `tab`, and the arrows reach the field as *actions*, and an action
/// consumes the keystroke before any `on_key_down` listener above it ever runs.
const PANEL_FIELD_CONTEXT: &str = "LauncherMenu > TextInput";

/// Bind the menu's own keys. Called once at startup.
///
/// Must run after [`crate::input::init`]: these share a context depth with the
/// field's own bindings, and the tie goes to whichever was registered last.
/// That is what lets `enter` here beat the field's submit.
pub fn init(cx: &mut App) {
    cx.bind_keys([
        key_binding(
            "secondary-shift-u",
            UpdatePickerClient,
            Some("ProviderModelPicker"),
            cx,
        ),
        key_binding(
            "secondary-shift-r",
            RestartPickerProvider,
            Some("ProviderModelPicker"),
            cx,
        ),
        key_binding(
            "secondary-r",
            RefreshPickerModels,
            Some("ProviderModelPicker"),
            cx,
        ),
        key_binding(
            "secondary-d",
            TogglePickerFavorite,
            Some("ModelFavoritePicker"),
            cx,
        ),
        key_binding("escape", DismissMenu, Some(MENU_CONTEXT), cx),
        key_binding("down", SelectNextEntry, Some(PANEL_FIELD_CONTEXT), cx),
        key_binding("up", SelectPreviousEntry, Some(PANEL_FIELD_CONTEXT), cx),
        key_binding("tab", SelectNextTab, Some(PANEL_FIELD_CONTEXT), cx),
        key_binding(
            "shift-tab",
            SelectPreviousTab,
            Some(PANEL_FIELD_CONTEXT),
            cx,
        ),
        key_binding("enter", ConfirmEntry, Some(PANEL_FIELD_CONTEXT), cx),
    ]);
}

use crate::platform::key_binding;
use crate::theme::Theme;
use crate::ui::{icon, tokens};

/// One row of a menu.
#[derive(Clone)]
pub enum MenuItem {
    Entry {
        label: SharedString,
        icon: Option<&'static str>,
        /// Draws a trailing check, for menus that present a current choice.
        selected: bool,
        /// Shown greyed and inert. Preferred over omitting the row when the
        /// action is temporarily unavailable, so the menu keeps a stable shape.
        disabled: bool,
        #[allow(clippy::type_complexity)]
        on_click: Rc<dyn Fn(&mut Window, &mut App)>,
    },
    /// Opens a one-level flyout beside the parent card. `value` keeps the
    /// current choice visible in the parent row, matching native inspector
    /// menus whose submenu is a preference rather than an action.
    Submenu {
        label: SharedString,
        value: Option<SharedString>,
        #[allow(clippy::type_complexity)]
        items: Rc<dyn Fn(&mut App) -> Vec<MenuItem>>,
    },
    /// A caller-drawn row, for choices that need more than a label — a badge, a
    /// secondary line, an inline swatch. Clickable when `on_click` is set.
    Custom {
        #[allow(clippy::type_complexity)]
        render: Rc<dyn Fn(&mut Window, &mut App) -> AnyElement>,
        #[allow(clippy::type_complexity)]
        on_click: Option<Rc<dyn Fn(&mut Window, &mut App)>>,
    },
    /// A non-interactive caption grouping the rows beneath it.
    Header(SharedString),
    Separator,
}

impl MenuItem {
    pub fn new(
        label: impl Into<SharedString>,
        on_click: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        Self::Entry {
            label: label.into(),
            icon: None,
            selected: false,
            disabled: false,
            on_click: Rc::new(on_click),
        }
    }

    /// A caller-drawn row. `render` runs on every frame the menu is open.
    pub fn custom(render: impl Fn(&mut Window, &mut App) -> AnyElement + 'static) -> Self {
        Self::Custom {
            render: Rc::new(render),
            on_click: None,
        }
    }

    pub fn submenu_with_value(
        label: impl Into<SharedString>,
        value: impl Into<SharedString>,
        items: impl Fn(&mut App) -> Vec<MenuItem> + 'static,
    ) -> Self {
        Self::Submenu {
            label: label.into(),
            value: Some(value.into()),
            items: Rc::new(items),
        }
    }

    pub fn on_click(mut self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        if let Self::Custom { on_click, .. } = &mut self {
            *on_click = Some(Rc::new(handler));
        }
        self
    }

    pub fn selected(mut self, value: bool) -> Self {
        if let Self::Entry { selected, .. } = &mut self {
            *selected = value;
        }
        self
    }

    pub fn disabled(mut self, value: bool) -> Self {
        if let Self::Entry { disabled, .. } = &mut self {
            *disabled = value;
        }
        self
    }

    pub fn icon(mut self, path: &'static str) -> Self {
        if let Self::Entry { icon, .. } = &mut self {
            *icon = Some(path);
        }
        self
    }

    fn is_focusable(&self) -> bool {
        match self {
            Self::Entry { disabled, .. } => !disabled,
            Self::Submenu { .. } => true,
            Self::Custom { on_click, .. } => on_click.is_some(),
            Self::Header(_) | Self::Separator => false,
        }
    }

    fn click_handler(self) -> Option<Rc<dyn Fn(&mut Window, &mut App)>> {
        match self {
            Self::Entry {
                disabled: false,
                on_click,
                ..
            } => Some(on_click),
            Self::Entry { disabled: true, .. } => None,
            Self::Custom { on_click, .. } => on_click,
            Self::Submenu { .. } | Self::Header(_) | Self::Separator => None,
        }
    }
}

/// Where an open menu is anchored, in window coordinates.
#[derive(Default)]
struct MenuState {
    open: Option<Point<Pixels>>,
    previous_focus: Option<gpui::WeakFocusHandle>,
    generation: u64,
    /// Optional placement bounds for a split control. Only the trigger's
    /// own bounds participate in hit testing and outside-click dismissal.
    anchor_bounds: Option<Bounds<Pixels>>,
    /// A nested hit target can contribute actions to its ancestor's menu.
    /// Snapshot them on opening so streaming/reflow cannot retarget an action.
    pending_context_items: Vec<MenuItem>,
    context_items: Vec<MenuItem>,
    /// Keyboard cursor over focusable entries.
    highlighted: Option<usize>,
    /// Parent item whose flyout is visible.
    active_submenu: Option<usize>,
    /// Keyboard cursor inside the visible flyout.
    submenu_highlighted: Option<usize>,
    /// Whether arrow-key navigation currently belongs to the flyout.
    submenu_focused: bool,
    /// A dropdown/popover trigger toggles its own surface on left click. The
    /// outside-click capture must leave that click alone so the later trigger
    /// handler can close it; a context-menu row has no such handler.
    trigger_click_toggles: bool,
    /// Nested popovers or dropdowns launched from inside this surface.
    children: Vec<ContextMenuHandle>,
    /// Deferred paint priority (`1` for top-level menus, incremented for
    /// nested surfaces so they always paint above their parent).
    deferred_priority: usize,
}

/// Cross-frame state for one context menu. The owner keeps one per menu site.
#[derive(Clone)]
pub struct ContextMenuHandle {
    state: Rc<RefCell<MenuState>>,
    /// Stable focus identity shared by dropdown and keyboard context triggers.
    trigger_focus: FocusHandle,
    focus: FocusHandle,
    /// The trigger's bounds as of the last frame, so a dropdown can align under
    /// it. Recorded by a zero-cost canvas inside the trigger.
    trigger_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// The painted card bounds as of the last frame, used so a parent surface's
    /// outside-click handler can ignore clicks that land inside an open child.
    surface_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Notified with the new open state whenever the menu toggles, in order.
    /// The composer's caret preservation is one of these; a site can add its
    /// own on top.
    #[allow(clippy::type_complexity)]
    on_toggle: Rc<Vec<Rc<dyn Fn(bool, &mut Window, &mut App)>>>,
}

impl ContextMenuHandle {
    pub fn new(cx: &mut App) -> Self {
        Self {
            state: Rc::new(RefCell::new(MenuState {
                deferred_priority: 1,
                ..MenuState::default()
            })),
            trigger_focus: cx.focus_handle().tab_stop(true),
            focus: cx.focus_handle(),
            trigger_bounds: Rc::new(Cell::new(None)),
            surface_bounds: Rc::new(Cell::new(None)),
            on_toggle: Rc::new(Vec::new()),
        }
    }

    /// Register a nested dropdown or popover opened from inside this surface.
    /// Clicks inside an open child will not dismiss the parent, closing the
    /// parent cascades to open children, and the child paints at a higher
    /// deferred priority.
    pub fn attach_child(&self, child: &ContextMenuHandle) {
        if Rc::ptr_eq(&self.state, &child.state) {
            return;
        }
        let parent_priority = self.deferred_priority();
        {
            let mut state = self.state.borrow_mut();
            if !state
                .children
                .iter()
                .any(|existing| Rc::ptr_eq(&existing.state, &child.state))
            {
                state.children.push(child.clone());
            }
        }
        let mut child_state = child.state.borrow_mut();
        let next_priority = parent_priority.saturating_add(1);
        if child_state.deferred_priority < next_priority {
            child_state.deferred_priority = next_priority;
        }
    }

    fn deferred_priority(&self) -> usize {
        self.state.borrow().deferred_priority.max(1)
    }

    fn contains_descendant_hit(&self, position: Point<Pixels>) -> bool {
        let children = self.state.borrow().children.clone();
        for child in children {
            if !child.is_open() {
                continue;
            }
            let on_surface = child
                .surface_bounds
                .get()
                .is_some_and(|bounds| bounds.contains(&position));
            let on_trigger = child.state.borrow().trigger_click_toggles
                && child
                    .trigger_bounds
                    .get()
                    .is_some_and(|bounds| bounds.contains(&position));
            if on_surface || on_trigger || child.contains_descendant_hit(position) {
                return true;
            }
        }
        false
    }

    /// Stable focus identity for a keyboard-operable menu trigger.
    pub fn trigger_focus(&self) -> &FocusHandle {
        &self.trigger_focus
    }

    /// Observe open/close transitions. Called only on an actual change, in the
    /// order the observers were added.
    pub fn on_toggle(mut self, handler: impl Fn(bool, &mut Window, &mut App) + 'static) -> Self {
        let mut handlers = (*self.on_toggle).clone();
        handlers.push(Rc::new(handler));
        self.on_toggle = Rc::new(handlers);
        self
    }

    fn notify_toggle(&self, open: bool, window: &mut Window, cx: &mut App) {
        for handler in self.on_toggle.iter() {
            handler(open, window, cx);
        }
    }

    pub fn is_open(&self) -> bool {
        self.state.borrow().open.is_some()
    }

    pub fn set_context_items(&self, items: Vec<MenuItem>) {
        self.state.borrow_mut().pending_context_items = items;
    }

    /// The card's focus handle, for content-focusing surfaces whose panel has
    /// no input of its own: focusing the card puts the menu key context on
    /// the dispatch path, which is what lets `escape` dismiss it.
    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus
    }

    /// Place this probe inside a compound control to anchor the popup to
    /// its full outline without making sibling buttons toggle the popup.
    pub fn anchor_bounds_probe(&self) -> impl IntoElement + use<> {
        let state = self.state.clone();
        canvas(
            move |bounds, _, _| state.borrow_mut().anchor_bounds = Some(bounds),
            |_, _, _, _| (),
        )
        .absolute()
        .inset_0()
    }

    fn anchor_bounds(&self) -> Option<Bounds<Pixels>> {
        self.state
            .borrow()
            .anchor_bounds
            .or(self.trigger_bounds.get())
    }

    /// Opens a context menu from its trigger instead of a pointer event. The
    /// card begins just under the row, avoiding an overlap with its focus ring.
    pub fn has_trigger_bounds(&self) -> bool {
        self.trigger_bounds.get().is_some()
    }

    pub fn open_context_menu(&self, window: &mut Window, cx: &mut App) {
        let position = self
            .trigger_bounds
            .get()
            .map(|bounds| Point::new(bounds.left() + px(8.0), bounds.bottom()))
            .unwrap_or_else(|| window.mouse_position());
        open_menu(self, position, SurfaceFocus::Card, false, window, cx);
    }

    pub fn close(&self, window: &mut Window, cx: &mut App) {
        let children = self.state.borrow().children.clone();
        for child in children {
            if child.is_open() {
                child.close(window, cx);
            }
        }
        let (was_open, previous) = {
            let mut state = self.state.borrow_mut();
            let was_open = state.open.is_some();
            state.open = None;
            state.pending_context_items.clear();
            state.context_items.clear();
            state.highlighted = None;
            state.active_submenu = None;
            state.submenu_highlighted = None;
            state.submenu_focused = false;
            state.trigger_click_toggles = false;
            (was_open, state.previous_focus.take())
        };
        self.surface_bounds.set(None);
        if was_open {
            if self.focus.is_focused(window)
                && let Some(previous) = previous.and_then(|focus| focus.upgrade())
                && previous.is_rendered(window)
            {
                window.focus(&previous, cx);
            }
            self.notify_toggle(false, window, cx);
        }
    }

    /// Wait for the deferred card to enter the dispatch tree. A rapid
    /// dismissal, reopen or focus move must invalidate the pending request.
    pub fn focus_card_after_open(&self, window: &mut Window) {
        let generation = self.state.borrow().generation;
        let handle = self.clone();
        window.on_next_frame(move |window, _| {
            window.on_next_frame(move |window, cx| {
                let state = handle.state.borrow();
                if state.open.is_none()
                    || state.generation != generation
                    || !handle.focus.is_rendered(window)
                {
                    return;
                }
                if window.focused(cx).is_some_and(|current| {
                    current != handle.trigger_focus
                        && !state
                            .previous_focus
                            .as_ref()
                            .is_some_and(|old| old == &current)
                }) {
                    return;
                }
                drop(state);
                window.focus(&handle.focus, cx);
            });
        });
    }

    /// Dismiss for a mouse down outside the card, except a left click on a
    /// dropdown/popover trigger: its own bubble-phase handler is the toggle,
    /// and it runs after this capture-phase listener. Closing here first would
    /// make that handler see a closed menu and reopen it.
    fn dismiss_on_down_out(&self, event: &MouseDownEvent, window: &mut Window, cx: &mut App) {
        let on_toggling_trigger = self.state.borrow().trigger_click_toggles
            && event.button == MouseButton::Left
            && self
                .trigger_bounds
                .get()
                .is_some_and(|bounds| bounds.contains(&event.position));
        if on_toggling_trigger || self.contains_descendant_hit(event.position) {
            return;
        }
        self.close(window, cx);
        window.refresh();
    }

    fn open_at(
        &self,
        position: Point<Pixels>,
        trigger_click_toggles: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        let was_open = {
            let mut state = self.state.borrow_mut();
            let was_open = state.open.is_some();
            if !was_open {
                state.previous_focus = window.focused(cx).map(|focus| focus.downgrade());
            }
            state.generation = state.generation.wrapping_add(1);
            state.open = Some(position);
            state.context_items = std::mem::take(&mut state.pending_context_items);
            state.highlighted = None;
            state.active_submenu = None;
            state.submenu_highlighted = None;
            state.submenu_focused = false;
            state.trigger_click_toggles = trigger_click_toggles;
            was_open
        };
        if !was_open {
            self.notify_toggle(true, window, cx);
        }
    }
}

/// Deferred inputs join the dispatch tree after the surface is painted.
/// A closed dialog or a picker that changed mode no longer owns its input.
pub(crate) fn focus_after_mount(target: FocusHandle, window: &mut Window) {
    window.on_next_frame(move |window, _| {
        window.on_next_frame(move |window, cx| {
            if target.is_rendered(window) {
                window.focus(&target, cx);
            }
        });
    });
}

/// Whether the opened surface takes focus itself.
///
/// A [`MenuCard`] tracks the handle's focus and needs it to see arrow keys. A
/// [`PopoverCard`] does not track it, so focusing the handle would detach focus
/// from the window's dispatch tree — and blur whatever the panel's content
/// focused for itself, such as a search field.
#[derive(Clone, Copy, Eq, PartialEq)]
enum SurfaceFocus {
    Card,
    Content,
}

/// Open at `position`, handing focus to the card when it owns focus.
///
/// The card is deferred, so its focus handle joins the dispatch tree only after
/// the deferred draw. Until then keystrokes cannot reach the menu.
fn open_menu(
    handle: &ContextMenuHandle,
    position: Point<Pixels>,
    focus_target: SurfaceFocus,
    trigger_click_toggles: bool,
    window: &mut Window,
    cx: &mut App,
) {
    // Runs the toggle observers, which is where a content-focusing surface
    // schedules its own focus. Ours is scheduled after, so it would win — only
    // request it when the card is what should end up focused.
    handle.open_at(position, trigger_click_toggles, window, cx);
    if focus_target == SurfaceFocus::Card {
        handle.focus_card_after_open(window);
    }
    window.refresh();
}

/// A zero-cost canvas that records its parent's bounds into the handle.
///
/// `inset_0` rather than `size_full`: an absolutely positioned child sizes
/// against its containing block, so `size_full` inside a padded trigger reports
/// the *content* box and the menu ends up indented by the trigger's padding.
fn surface_bounds_probe(handle: &ContextMenuHandle) -> impl IntoElement {
    let bounds = handle.surface_bounds.clone();
    canvas(
        move |probe: Bounds<Pixels>, _, _| bounds.set(Some(probe)),
        |_, _, _, _| (),
    )
    .absolute()
    .inset_0()
}

fn trigger_bounds_probe(handle: &ContextMenuHandle) -> impl IntoElement {
    let bounds = handle.trigger_bounds.clone();
    canvas(
        move |probe: Bounds<Pixels>, _, _| bounds.set(Some(probe)),
        |_, _, _, _| (),
    )
    .absolute()
    .inset_0()
}

/// Where a dropdown's card sits relative to its trigger.
///
/// Side matters as much as alignment here: the composer's controls live at the
/// bottom of the window, so their menus have to grow upward or they open off
/// screen and get snapped back over the trigger.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MenuAlign {
    /// Below the trigger, left edges aligned.
    #[default]
    BelowLeft,
    /// Below the trigger, horizontally centered.
    BelowCenter,
    /// Below the trigger, right edges aligned.
    BelowRight,
    /// Above the trigger, left edges aligned.
    AboveLeft,
    /// Above the trigger, horizontally centered.
    AboveCenter,
    /// Above the trigger, right edges aligned.
    AboveRight,
}

impl MenuAlign {
    fn above(self) -> bool {
        matches!(self, Self::AboveLeft | Self::AboveCenter | Self::AboveRight)
    }

    fn centered(self) -> bool {
        matches!(self, Self::BelowCenter | Self::AboveCenter)
    }

    fn right_aligned(self) -> bool {
        matches!(self, Self::BelowRight | Self::AboveRight)
    }

    fn from_sides(above: bool, right_aligned: bool) -> Self {
        match (above, right_aligned) {
            (false, false) => Self::BelowLeft,
            (false, true) => Self::BelowRight,
            (true, false) => Self::AboveLeft,
            (true, true) => Self::AboveRight,
        }
    }

    /// The point on the trigger the card attaches to.
    fn anchor_point(self, bounds: gpui::Bounds<Pixels>, gap: Pixels) -> Point<Pixels> {
        let x = if self.centered() {
            bounds.center().x
        } else if self.right_aligned() {
            bounds.right()
        } else {
            bounds.left()
        };
        let y = if self.above() {
            bounds.top() - gap
        } else {
            bounds.bottom() + gap
        };
        Point::new(x, y)
    }
}

/// Final placement for an anchored surface after `flip` and `shift`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct FloatingPlacement {
    bounds: Bounds<Pixels>,
    align: MenuAlign,
}

/// Resolve a trigger-aware placement using Floating UI's core policy:
///
/// 1. Keep the requested vertical side while it fits.
/// 2. Flip to the opposite side when it fits better.
/// 3. For edge-aligned cards, try the opposite edge. Shift inside the viewport.
///
/// Unlike GPUI's point-based anchor switching, a vertical flip uses the
/// trigger's opposite edge, so the card never lands across the trigger merely
/// because the preferred side ran out of room.
fn resolve_floating_placement(
    trigger: Bounds<Pixels>,
    surface_size: Size<Pixels>,
    viewport: Bounds<Pixels>,
    preferred: MenuAlign,
    gap: Pixels,
    margin: Pixels,
) -> FloatingPlacement {
    let viewport_left = f32::from(viewport.left() + margin);
    let viewport_right = f32::from(viewport.right() - margin);
    let viewport_top = f32::from(viewport.top() + margin);
    let viewport_bottom = f32::from(viewport.bottom() - margin);
    let trigger_left = f32::from(trigger.left());
    let trigger_right = f32::from(trigger.right());
    let trigger_top = f32::from(trigger.top());
    let trigger_bottom = f32::from(trigger.bottom());
    let width = f32::from(surface_size.width);
    let height = f32::from(surface_size.height);
    let gap = f32::from(gap);

    let above_space = (trigger_top - gap - viewport_top).max(0.0);
    let below_space = (viewport_bottom - trigger_bottom - gap).max(0.0);
    let preferred_above = preferred.above();
    let preferred_space = if preferred_above {
        above_space
    } else {
        below_space
    };
    let opposite_space = if preferred_above {
        below_space
    } else {
        above_space
    };
    let above = if height <= preferred_space || preferred_space >= opposite_space {
        preferred_above
    } else {
        !preferred_above
    };

    let (align, mut x) = if preferred.centered() {
        let align = if above {
            MenuAlign::AboveCenter
        } else {
            MenuAlign::BelowCenter
        };
        (align, f32::from(trigger.center().x) - width / 2.0)
    } else {
        let overflow =
            |x: f32| (viewport_left - x).max(0.0) + (x + width - viewport_right).max(0.0);
        let preferred_right = preferred.right_aligned();
        let (preferred_x, opposite_x) = if preferred_right {
            (trigger_right - width, trigger_left)
        } else {
            (trigger_left, trigger_right - width)
        };
        if overflow(preferred_x) <= overflow(opposite_x) {
            (MenuAlign::from_sides(above, preferred_right), preferred_x)
        } else {
            (MenuAlign::from_sides(above, !preferred_right), opposite_x)
        }
    };
    let mut y = if above {
        trigger_top - gap - height
    } else {
        trigger_bottom + gap
    };

    // `shift`: keep the chosen side and alignment, moving only enough to stay
    // inside the viewport. If a card is larger than the usable viewport, pin
    // it to the leading edge; a caller can then constrain its own contents.
    let usable_width = (viewport_right - viewport_left).max(0.0);
    if width <= usable_width {
        x = x.clamp(viewport_left, viewport_right - width);
    } else {
        x = viewport_left;
    }
    let usable_height = (viewport_bottom - viewport_top).max(0.0);
    if height <= usable_height {
        y = y.clamp(viewport_top, viewport_bottom - height);
    } else {
        y = viewport_top;
    }

    FloatingPlacement {
        bounds: Bounds::new(Point::new(px(x), px(y)), surface_size),
        align,
    }
}

/// A measured, trigger-aware deferred surface. This mirrors GPUI's
/// `Anchored` element lifecycle, but resolves placement from the trigger's
/// rectangle instead of a single point so vertical flips remain attached to
/// the correct edge.
struct FloatingSurface {
    child: AnyElement,
    trigger: Bounds<Pixels>,
    preferred: MenuAlign,
    gap: Pixels,
    margin: Pixels,
}

struct FloatingSurfaceState {
    child_layout_id: LayoutId,
}

impl FloatingSurface {
    fn new(
        child: AnyElement,
        trigger: Bounds<Pixels>,
        preferred: MenuAlign,
        gap: Pixels,
        margin: Pixels,
    ) -> Self {
        Self {
            child,
            trigger,
            preferred,
            gap,
            margin,
        }
    }
}

impl Element for FloatingSurface {
    type RequestLayoutState = FloatingSurfaceState;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let child_layout_id = self.child.request_layout(window, cx);
        let layout_id = window.request_layout(
            Style {
                position: Position::Absolute,
                display: Display::Flex,
                ..Style::default()
            },
            [child_layout_id],
            cx,
        );
        (layout_id, FloatingSurfaceState { child_layout_id })
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let surface_size = window.layout_bounds(request_layout.child_layout_id).size;
        let viewport = Bounds::new(Point::default(), window.viewport_size());
        let margin = self.margin + window.client_inset().unwrap_or(px(0.0));
        let placement = resolve_floating_placement(
            self.trigger,
            surface_size,
            viewport,
            self.preferred,
            self.gap,
            margin,
        );
        let offset = placement.bounds.origin - bounds.origin;
        let offset = Point::new(offset.x.round(), offset.y.round());
        window.with_element_offset(offset, |window| self.child.prepaint(window, cx));
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.paint(window, cx);
    }
}

/// A dropdown menu anchored under its trigger, toggled by a left click.
///
/// Unlike a context menu it aligns to the trigger rather than the pointer, so
/// the handle carries the trigger's last-known bounds. Those are a frame old,
/// which is invisible in practice: a trigger does not move between the click
/// and the menu appearing.
pub fn dropdown_menu<E>(
    trigger: E,
    id: impl Into<ElementId>,
    handle: &ContextMenuHandle,
    align: MenuAlign,
    items: impl Fn(&mut App) -> Vec<MenuItem> + 'static,
) -> AnyElement
where
    E: ParentElement + Styled + InteractiveElement + IntoElement + 'static,
{
    let id: ElementId = id.into();
    let items = Rc::new(items);
    anchored_surface(trigger, handle, align, SurfaceFocus::Card, move |handle| {
        MenuCard {
            id: id.clone(),
            handle: handle.clone(),
            items: items.clone(),
        }
        .into_any_element()
    })
}

/// A dropdown-anchored panel holding arbitrary content.
///
/// Same trigger, anchoring and dismissal as [`dropdown_menu`], but the card
/// draws no chrome — the content owns its own surface — and it does not take
/// focus, so a search field inside can. Escape still works: the card declares
/// the menu key context, and key dispatch walks up to it from the focused
/// descendant.
pub fn popover<E>(
    trigger: E,
    handle: &ContextMenuHandle,
    align: MenuAlign,
    content: impl Fn(&ContextMenuHandle, &mut Window, &mut App) -> AnyElement + 'static,
) -> AnyElement
where
    E: ParentElement + Styled + InteractiveElement + IntoElement + 'static,
{
    let content = Rc::new(content);
    anchored_surface(
        trigger,
        handle,
        align,
        SurfaceFocus::Content,
        move |handle| {
            PopoverCard {
                handle: handle.clone(),
                content: content.clone(),
            }
            .into_any_element()
        },
    )
}

/// Open a [`popover`] anchored to its trigger's last recorded bounds, without
/// closing it if it is already open.
///
/// Returns `false` if the trigger has not drawn yet (no bounds recorded).
pub fn open_popover(
    handle: &ContextMenuHandle,
    align: MenuAlign,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    if handle.is_open() {
        return true;
    }
    let Some(anchor) = handle
        .anchor_bounds()
        .map(|bounds| align.anchor_point(bounds, px(TRIGGER_GAP)))
    else {
        return false;
    };
    open_menu(handle, anchor, SurfaceFocus::Content, true, window, cx);
    true
}

/// Toggle a [`popover`] as if its trigger were clicked, for keyboard shortcuts.
///
/// Anchors to the trigger's last recorded bounds, so it no-ops until the
/// trigger has drawn at least once. The handle's toggle observers may update
/// the owning entity, so a caller holding that entity's lease must defer this.
pub fn toggle_popover(
    handle: &ContextMenuHandle,
    align: MenuAlign,
    window: &mut Window,
    cx: &mut App,
) {
    if handle.is_open() {
        handle.close(window, cx);
        window.refresh();
        return;
    }
    let _ = open_popover(handle, align, window, cx);
}

/// The shared half of both dropdown surfaces: a trigger that records its bounds
/// and toggles the handle, plus the open card deferred and anchored to it.
fn anchored_surface<E>(
    trigger: E,
    handle: &ContextMenuHandle,
    align: MenuAlign,
    focus_target: SurfaceFocus,
    card: impl Fn(&ContextMenuHandle) -> AnyElement + 'static,
) -> AnyElement
where
    E: ParentElement + Styled + InteractiveElement + IntoElement + 'static,
{
    let open_at = handle.state.borrow().open;
    let toggle_handle = handle.clone();
    let key_handle = handle.clone();

    let trigger = trigger
        .relative()
        .track_focus(&handle.trigger_focus)
        .child(trigger_bounds_probe(handle))
        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
            toggle_anchored_surface(&toggle_handle, align, focus_target, window, cx);
            cx.stop_propagation();
        })
        .on_key_down(move |event: &KeyDownEvent, window, cx| {
            if key_handle.trigger_focus.is_focused(window)
                && !event.keystroke.modifiers.modified()
                && matches!(event.keystroke.key.as_str(), "enter" | "space")
            {
                toggle_anchored_surface(&key_handle, align, focus_target, window, cx);
                cx.stop_propagation();
            }
        });

    let Some(position) = open_at else {
        return trigger.into_any_element();
    };
    let trigger_bounds = handle
        .anchor_bounds()
        .unwrap_or_else(|| Bounds::new(position, Size::default()));

    trigger
        .child(
            deferred(FloatingSurface::new(
                card(handle),
                trigger_bounds,
                align,
                px(TRIGGER_GAP),
                px(8.0),
            ))
            .with_priority(handle.deferred_priority()),
        )
        .into_any_element()
}

fn toggle_anchored_surface(
    handle: &ContextMenuHandle,
    align: MenuAlign,
    focus_target: SurfaceFocus,
    window: &mut Window,
    cx: &mut App,
) {
    if handle.is_open() {
        handle.close(window, cx);
        window.refresh();
        return;
    }
    let anchor = handle
        .anchor_bounds()
        .map(|bounds| align.anchor_point(bounds, px(TRIGGER_GAP)))
        .unwrap_or_else(|| window.mouse_position());
    open_menu(handle, anchor, focus_target, true, window, cx);
}

/// A chrome-less card: dismissal and the menu key context, nothing else.
#[derive(IntoElement)]
struct PopoverCard {
    handle: ContextMenuHandle,
    #[allow(clippy::type_complexity)]
    content: Rc<dyn Fn(&ContextMenuHandle, &mut Window, &mut App) -> AnyElement>,
}

impl RenderOnce for PopoverCard {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let body = (self.content)(&self.handle, window, cx);
        div()
            .relative()
            .occlude()
            .key_context(MENU_CONTEXT)
            .on_action({
                let handle = self.handle.clone();
                move |_: &DismissMenu, window, cx| {
                    handle.close(window, cx);
                    window.refresh();
                }
            })
            .on_mouse_down_out({
                let handle = self.handle.clone();
                move |event, window, cx| handle.dismiss_on_down_out(event, window, cx)
            })
            .child(body)
            .child(surface_bounds_probe(&self.handle))
    }
}

/// Attach a context menu to `element`.
///
/// `items` is called only when the menu opens, so building the item list — which
/// may capture message content or run availability checks — never costs
/// anything on an ordinary frame.
pub fn context_menu<E>(
    element: E,
    id: impl Into<ElementId>,
    handle: &ContextMenuHandle,
    items: impl Fn(&mut App) -> Vec<MenuItem> + 'static,
) -> AnyElement
where
    E: ParentElement + Styled + InteractiveElement + IntoElement + 'static,
{
    let id: ElementId = id.into();
    let open_at = handle.state.borrow().open;
    let handle_for_down = handle.clone();
    let items = Rc::new(items);
    let items_for_down = items.clone();

    let element = element
        .relative()
        .child(trigger_bounds_probe(handle))
        .on_mouse_down(
            MouseButton::Right,
            move |event: &MouseDownEvent, window, cx| {
                if handle_for_down
                    .state
                    .borrow()
                    .pending_context_items
                    .is_empty()
                    && items_for_down(cx).is_empty()
                {
                    return;
                }
                open_menu(
                    &handle_for_down,
                    event.position,
                    SurfaceFocus::Card,
                    false,
                    window,
                    cx,
                );
                cx.stop_propagation();
                window.prevent_default();
            },
        );

    let Some(position) = open_at else {
        return element.into_any_element();
    };

    element
        .child(
            deferred(
                anchored()
                    .position(position)
                    .snap_to_window_with_margin(px(8.0))
                    .child(MenuCard {
                        id,
                        handle: handle.clone(),
                        items,
                    }),
            )
            .with_priority(handle.deferred_priority()),
        )
        .into_any_element()
}

#[derive(IntoElement)]
struct MenuCard {
    id: ElementId,
    handle: ContextMenuHandle,
    #[allow(clippy::type_complexity)]
    items: Rc<dyn Fn(&mut App) -> Vec<MenuItem>>,
}

impl RenderOnce for MenuCard {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = Theme::current(cx);
        let item_builder: Rc<dyn Fn(&mut App) -> Vec<MenuItem>> = {
            let handle = self.handle.clone();
            let base_items = self.items.clone();
            Rc::new(move |cx| {
                let mut items = handle.state.borrow().context_items.clone();
                items.extend(base_items(cx));
                items
            })
        };
        let items = item_builder(cx);
        let focusable = focusable_indexes(&items);
        let (highlighted, active_submenu, submenu_highlighted) = {
            let state = self.handle.state.borrow();
            (
                state.highlighted,
                state.active_submenu,
                state.submenu_highlighted,
            )
        };
        let submenu = active_submenu.and_then(|index| {
            let MenuItem::Submenu { items, .. } = items.get(index)? else {
                return None;
            };
            Some((index, items(cx)))
        });

        let mut root_card = div()
            .id(self.id)
            .role(gpui::Role::Menu)
            .min_w(px(176.0))
            .max_w(px(320.0))
            .py(tokens::space::xs())
            .rounded(tokens::radius::md())
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.raised)
            .flex()
            .flex_col();

        for (index, item) in items.into_iter().enumerate() {
            root_card = root_card.child(render_menu_item(
                item,
                index,
                highlighted == Some(index) || active_submenu == Some(index),
                false,
                &theme,
                self.handle.clone(),
                window,
                cx,
            ));
        }

        let mut surface = div()
            .relative()
            .occlude()
            .track_focus(&self.handle.focus)
            .key_context(MENU_CONTEXT)
            .flex()
            .items_start()
            .on_action({
                let handle = self.handle.clone();
                move |_: &DismissMenu, window, cx| {
                    handle.close(window, cx);
                    window.refresh();
                }
            })
            .on_mouse_down_out({
                let handle = self.handle.clone();
                move |event, window, cx| handle.dismiss_on_down_out(event, window, cx)
            })
            .on_key_down({
                let handle = self.handle.clone();
                let focusable = focusable.clone();
                let items = item_builder.clone();
                move |event: &KeyDownEvent, window, cx| {
                    on_menu_key(&handle, &focusable, &items, event, window, cx);
                }
            })
            .child(root_card);

        if let Some((parent_index, submenu_items)) = submenu {
            let mut submenu_card = div()
                .id(SharedString::from(format!("submenu-{parent_index}")))
                .ml(px(-4.0))
                .min_w(px(176.0))
                .max_w(px(320.0))
                .py(tokens::space::xs())
                .rounded(tokens::radius::md())
                .border_1()
                .border_color(theme.border_strong)
                .bg(theme.raised)
                .flex()
                .flex_col();
            for (index, item) in submenu_items.into_iter().enumerate() {
                submenu_card = submenu_card.child(render_menu_item(
                    item,
                    index,
                    submenu_highlighted == Some(index),
                    true,
                    &theme,
                    self.handle.clone(),
                    window,
                    cx,
                ));
            }
            surface = surface.child(submenu_card);
        }
        surface.child(surface_bounds_probe(&self.handle))
    }
}

fn render_menu_item(
    item: MenuItem,
    index: usize,
    highlighted: bool,
    in_submenu: bool,
    theme: &Theme,
    handle: ContextMenuHandle,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    match item {
        MenuItem::Separator => super::h_divider(theme.border)
            .my(px(4.0))
            .mx(px(6.0))
            .into_any_element(),
        MenuItem::Header(label) => div()
            .px(px(12.0))
            .pt(px(6.0))
            .pb(px(3.0))
            .text_size(tokens::font::caption())
            .line_height(tokens::font::caption_line())
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.text_tertiary)
            .child(label)
            .into_any_element(),
        MenuItem::Entry {
            label,
            icon: item_icon,
            selected,
            disabled,
            on_click,
        } => {
            let color = match (disabled, selected) {
                (true, _) => theme.text_ghost,
                (false, true) => theme.text,
                (false, false) => theme.text_secondary,
            };
            let entry = row(
                index,
                highlighted,
                theme,
                handle.clone(),
                (!disabled).then_some(on_click),
            )
            .role(gpui::Role::MenuItem)
            .aria_label(label.clone())
            .aria_selected(selected)
            .when(highlighted, |entry| entry.aria_active_descendant())
            .text_color(color)
            .when(selected, |element| element.font_weight(FontWeight::MEDIUM))
            .when_some(item_icon, |element, path| {
                element.child(icon(path, tokens::size::ICON_SM, color))
            })
            .child(div().flex_1().min_w_0().truncate().child(label))
            .when(selected, |element| {
                element.child(icon(
                    "icons/check.svg",
                    tokens::size::ICON_XS,
                    theme.text_secondary,
                ))
            });
            track_pointer_highlight(entry, index, in_submenu, disabled, handle).into_any_element()
        }
        MenuItem::Submenu {
            label,
            value,
            items: _,
        } => {
            // Launcher currently exposes one flyout level. Keeping a nested
            // submenu row inert prevents a child builder from accidentally
            // stealing the parent flyout's keyboard state.
            if in_submenu {
                return row(index, highlighted, theme, handle, None)
                    .text_color(theme.text_ghost)
                    .child(div().flex_1().min_w_0().truncate().child(label))
                    .child(icon("icons/chevron-right.svg", 10.0, theme.text_ghost))
                    .into_any_element();
            }
            let hover = theme.overlay;
            let hover_handle = handle.clone();
            let click_handle = handle.clone();
            row(index, highlighted, theme, handle, None)
                .role(gpui::Role::MenuItem)
                .aria_label(label.clone())
                .cursor_pointer()
                .hover(move |element| element.bg(hover))
                .text_color(theme.text_secondary)
                .on_hover(move |hovered, window, _| {
                    if *hovered {
                        open_submenu(&hover_handle, index, false);
                        window.refresh();
                    }
                })
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    open_submenu(&click_handle, index, false);
                    window.refresh();
                    cx.stop_propagation();
                })
                .child(div().flex_1().min_w_0().truncate().child(label))
                .when_some(value, |element, value| {
                    element.child(
                        div()
                            .flex_none()
                            .text_color(theme.text_tertiary)
                            .child(value),
                    )
                })
                .child(icon("icons/chevron-right.svg", 10.0, theme.text_tertiary))
                .into_any_element()
        }
        MenuItem::Custom { render, on_click } => {
            let body = render(window, cx);
            match on_click {
                Some(on_click) => {
                    let entry =
                        row(index, highlighted, theme, handle.clone(), Some(on_click)).child(body);
                    track_pointer_highlight(entry, index, in_submenu, false, handle)
                        .into_any_element()
                }
                // Non-interactive rows still need the row's insets so they
                // line up with the entries around them.
                None => div().mx(px(4.0)).px(px(8.0)).child(body).into_any_element(),
            }
        }
    }
}

fn open_submenu(handle: &ContextMenuHandle, index: usize, keyboard: bool) {
    let mut state = handle.state.borrow_mut();
    if state.active_submenu != Some(index) {
        state.submenu_highlighted = None;
    }
    state.highlighted = Some(index);
    state.active_submenu = Some(index);
    state.submenu_focused = keyboard;
}

fn track_pointer_highlight(
    row: gpui::Stateful<gpui::Div>,
    index: usize,
    in_submenu: bool,
    disabled: bool,
    handle: ContextMenuHandle,
) -> gpui::Stateful<gpui::Div> {
    row.when(!disabled, |row| {
        row.on_hover(move |hovered, window, _| {
            if !*hovered {
                return;
            }
            let mut state = handle.state.borrow_mut();
            if in_submenu {
                state.submenu_highlighted = Some(index);
            } else {
                state.highlighted = Some(index);
                state.active_submenu = None;
                state.submenu_highlighted = None;
                state.submenu_focused = false;
            }
            window.refresh();
        })
    })
}

/// The shared row: consistent insets, plus hover, keyboard highlight and
/// close-then-act when it has a handler. A `None` handler renders the same
/// geometry inert, which is how a disabled entry keeps the menu's shape.
fn row(
    index: usize,
    highlighted: bool,
    theme: &Theme,
    handle: ContextMenuHandle,
    on_click: Option<Rc<dyn Fn(&mut Window, &mut App)>>,
) -> gpui::Stateful<gpui::Div> {
    let hover = theme.overlay;
    let highlight = theme.overlay_strong;
    div()
        .id(index)
        .mx(tokens::space::xs())
        .px(tokens::space::sm())
        .min_h(px(tokens::size::ROW_COMPACT))
        .rounded(tokens::radius::sm())
        .flex()
        .items_center()
        .gap(tokens::space::sm())
        .text_size(tokens::font::body())
        .line_height(tokens::font::body_line())
        .when(highlighted, |element| element.bg(highlight))
        .when_some(on_click, |element, on_click| {
            element
                .cursor_pointer()
                .hover(move |element| element.bg(hover))
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    handle.close(window, cx);
                    on_click(window, cx);
                    window.refresh();
                })
        })
}

fn focusable_indexes(items: &[MenuItem]) -> Rc<Vec<usize>> {
    Rc::new(
        items
            .iter()
            .enumerate()
            .filter(|(_, item)| item.is_focusable())
            .map(|(index, _)| index)
            .collect(),
    )
}

/// The next highlighted item index for a navigation key, wrapping at both ends.
/// `current` and the result are indexes into the *item list*, not into
/// `focusable`. `None` means the key does not navigate.
fn next_highlight(focusable: &[usize], current: Option<usize>, key: &str) -> Option<usize> {
    if focusable.is_empty() {
        return None;
    }
    let position =
        current.and_then(|item| focusable.iter().position(|candidate| *candidate == item));
    let next = match key {
        "down" => position.map_or(0, |index| (index + 1) % focusable.len()),
        "up" => position.map_or(focusable.len() - 1, |index| {
            (index + focusable.len() - 1) % focusable.len()
        }),
        "home" => 0,
        "end" => focusable.len() - 1,
        _ => return None,
    };
    Some(focusable[next])
}

fn on_menu_key(
    handle: &ContextMenuHandle,
    focusable: &[usize],
    items: &Rc<dyn Fn(&mut App) -> Vec<MenuItem>>,
    event: &KeyDownEvent,
    window: &mut Window,
    cx: &mut App,
) {
    let key = event.keystroke.key.as_str();
    if key == "escape" {
        handle.close(window, cx);
        window.refresh();
        cx.stop_propagation();
        return;
    }

    let (submenu_focused, active_submenu, submenu_current) = {
        let state = handle.state.borrow();
        (
            state.submenu_focused,
            state.active_submenu,
            state.submenu_highlighted,
        )
    };
    if submenu_focused {
        let submenu_items = active_submenu
            .and_then(|index| items(cx).into_iter().nth(index))
            .and_then(|item| match item {
                MenuItem::Submenu { items, .. } => Some(items(cx)),
                _ => None,
            });
        let Some(submenu_items) = submenu_items else {
            let mut state = handle.state.borrow_mut();
            state.active_submenu = None;
            state.submenu_highlighted = None;
            state.submenu_focused = false;
            window.refresh();
            return;
        };

        if key == "left" {
            let mut state = handle.state.borrow_mut();
            state.submenu_focused = false;
            state.submenu_highlighted = None;
            window.refresh();
            cx.stop_propagation();
            return;
        }

        let submenu_focusable = focusable_indexes(&submenu_items);
        if let Some(next) = next_highlight(&submenu_focusable, submenu_current, key) {
            handle.state.borrow_mut().submenu_highlighted = Some(next);
            window.refresh();
            cx.stop_propagation();
            return;
        }

        if matches!(key, "enter" | "space") {
            cx.stop_propagation();
            let Some(highlighted) = handle.state.borrow().submenu_highlighted else {
                return;
            };
            let activated = submenu_items
                .into_iter()
                .nth(highlighted)
                .and_then(MenuItem::click_handler);
            if let Some(on_click) = activated {
                handle.close(window, cx);
                on_click(window, cx);
                window.refresh();
            }
        }
        return;
    }

    if key == "left" && active_submenu.is_some() {
        let mut state = handle.state.borrow_mut();
        state.active_submenu = None;
        state.submenu_highlighted = None;
        state.submenu_focused = false;
        window.refresh();
        cx.stop_propagation();
        return;
    }
    if focusable.is_empty() {
        return;
    }

    let current = handle.state.borrow().highlighted;
    if let Some(next) = next_highlight(focusable, current, key) {
        let mut state = handle.state.borrow_mut();
        state.highlighted = Some(next);
        state.active_submenu = None;
        state.submenu_highlighted = None;
        state.submenu_focused = false;
        window.refresh();
        cx.stop_propagation();
        return;
    }

    if matches!(key, "right" | "enter" | "space") {
        cx.stop_propagation();
        let Some(highlighted) = handle.state.borrow().highlighted else {
            return;
        };
        // Rebuild to reach the entry's closure: the item list is intentionally
        // not retained between frames.
        let Some(item) = items(cx).into_iter().nth(highlighted) else {
            return;
        };
        match item {
            MenuItem::Submenu { items, .. } => {
                let submenu_items = items(cx);
                let first = focusable_indexes(&submenu_items).first().copied();
                let mut state = handle.state.borrow_mut();
                state.active_submenu = Some(highlighted);
                state.submenu_highlighted = first;
                state.submenu_focused = true;
                window.refresh();
            }
            item if matches!(key, "enter" | "space") => {
                if let Some(on_click) = item.click_handler() {
                    handle.close(window, cx);
                    on_click(window, cx);
                    window.refresh();
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, rc::Rc};

    use gpui::{Context, Modifiers, Render, TestAppContext, point, size};

    use super::*;

    /// Which anchored surface the harness mounts; both share
    /// `anchored_surface` but dismiss through different cards.
    #[derive(Clone, Copy)]
    enum Surface {
        Popover,
        Dropdown,
        Context,
    }

    struct Harness {
        handle: ContextMenuHandle,
        surface: Surface,
    }

    struct FocusedPopoverHarness {
        handle: ContextMenuHandle,
        descendant_focus: FocusHandle,
    }

    struct SubmenuHarness {
        handle: ContextMenuHandle,
        activated: Rc<Cell<bool>>,
    }

    #[test]
    fn floating_surface_keeps_a_preferred_side_that_fits() {
        let placement = resolve_floating_placement(
            Bounds::new(point(px(600.0), px(200.0)), size(px(100.0), px(20.0))),
            size(px(240.0), px(180.0)),
            Bounds::new(Point::default(), size(px(800.0), px(600.0))),
            MenuAlign::BelowRight,
            px(4.0),
            px(8.0),
        );

        assert_eq!(placement.align, MenuAlign::BelowRight);
        assert_eq!(placement.bounds.origin, point(px(460.0), px(224.0)));
    }

    #[test]
    fn floating_surface_flips_across_the_trigger_when_below_does_not_fit() {
        let trigger = Bounds::new(point(px(600.0), px(500.0)), size(px(100.0), px(20.0)));
        let placement = resolve_floating_placement(
            trigger,
            size(px(240.0), px(180.0)),
            Bounds::new(Point::default(), size(px(800.0), px(600.0))),
            MenuAlign::BelowRight,
            px(4.0),
            px(8.0),
        );

        assert_eq!(placement.align, MenuAlign::AboveRight);
        assert_eq!(placement.bounds.origin, point(px(460.0), px(316.0)));
        assert_eq!(placement.bounds.bottom() + px(4.0), trigger.top());
    }

    #[test]
    fn floating_surface_centers_on_the_trigger_even_after_a_vertical_flip() {
        for (top, align, y) in [
            (200.0, MenuAlign::BelowCenter, 224.0),
            (500.0, MenuAlign::AboveCenter, 316.0),
        ] {
            let trigger = Bounds::new(point(px(250.0), px(top)), size(px(100.0), px(20.0)));
            let placement = resolve_floating_placement(
                trigger,
                size(px(240.0), px(180.0)),
                Bounds::new(Point::default(), size(px(800.0), px(600.0))),
                MenuAlign::BelowCenter,
                px(4.0),
                px(8.0),
            );

            assert_eq!(placement.align, align);
            assert_eq!(placement.bounds.center().x, trigger.center().x);
            assert_eq!(placement.bounds.top(), px(y));
        }
    }

    #[test]
    fn floating_surface_shifts_centered_cards_to_the_nearest_viewport_margin() {
        for (left, x) in [(10.0, 8.0), (750.0, 552.0)] {
            let placement = resolve_floating_placement(
                Bounds::new(point(px(left), px(200.0)), size(px(40.0), px(20.0))),
                size(px(240.0), px(180.0)),
                Bounds::new(Point::default(), size(px(800.0), px(600.0))),
                MenuAlign::BelowCenter,
                px(4.0),
                px(8.0),
            );

            assert_eq!(placement.align, MenuAlign::BelowCenter);
            assert_eq!(placement.bounds.origin, point(px(x), px(224.0)));
        }
    }

    #[test]
    fn floating_surface_flips_alignment_before_shifting() {
        let placement = resolve_floating_placement(
            Bounds::new(point(px(10.0), px(200.0)), size(px(40.0), px(20.0))),
            size(px(240.0), px(180.0)),
            Bounds::new(Point::default(), size(px(800.0), px(600.0))),
            MenuAlign::BelowRight,
            px(4.0),
            px(8.0),
        );

        assert_eq!(placement.align, MenuAlign::BelowLeft);
        assert_eq!(placement.bounds.origin, point(px(10.0), px(224.0)));
    }

    #[test]
    fn floating_surface_shifts_oversized_content_to_the_viewport_margin() {
        let placement = resolve_floating_placement(
            Bounds::new(point(px(100.0), px(200.0)), size(px(40.0), px(20.0))),
            size(px(900.0), px(180.0)),
            Bounds::new(Point::default(), size(px(800.0), px(600.0))),
            MenuAlign::BelowLeft,
            px(4.0),
            px(8.0),
        );

        assert_eq!(placement.bounds.origin.x, px(8.0));
    }

    impl Render for Harness {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let trigger = div().w(px(120.0)).h(px(32.0));
            div()
                .size_full()
                .tab_index(0)
                .tab_group()
                .tab_stop(false)
                .child(match self.surface {
                    Surface::Popover => {
                        popover(trigger, &self.handle, MenuAlign::BelowLeft, |_, _, _| {
                            div().w(px(200.0)).h(px(100.0)).into_any_element()
                        })
                    }
                    Surface::Dropdown => dropdown_menu(
                        trigger,
                        "dropdown",
                        &self.handle,
                        MenuAlign::BelowLeft,
                        |_| vec![MenuItem::new("Entry", |_, _| {})],
                    ),
                    Surface::Context => context_menu(trigger, "context", &self.handle, |_| {
                        vec![MenuItem::new("Entry", |_, _| {})]
                    }),
                })
        }
    }

    impl Render for FocusedPopoverHarness {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let descendant_focus = self.descendant_focus.clone();
            popover(
                div().w(px(120.0)).h(px(32.0)),
                &self.handle,
                MenuAlign::BelowLeft,
                move |_, _, _| {
                    div()
                        .track_focus(&descendant_focus)
                        .w(px(200.0))
                        .h(px(100.0))
                        .into_any_element()
                },
            )
        }
    }

    impl Render for SubmenuHarness {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let activated = self.activated.clone();
            dropdown_menu(
                div().w(px(120.0)).h(px(32.0)),
                "submenu-dropdown",
                &self.handle,
                MenuAlign::BelowLeft,
                move |_| {
                    let activated = activated.clone();
                    vec![MenuItem::submenu_with_value(
                        "Grouping",
                        "Updated",
                        move |_| {
                            let activated = activated.clone();
                            vec![MenuItem::new("Project", move |_, _| {
                                activated.set(true);
                            })]
                        },
                    )]
                },
            )
        }
    }

    /// The trigger sits at the window origin, 120×32; the card hangs below it,
    /// so a point inside the trigger is outside the card and vice versa.
    fn assert_trigger_toggles(surface: Surface, cx: &mut TestAppContext) {
        let handle = cx.update(ContextMenuHandle::new);
        let harness = Harness {
            handle: handle.clone(),
            surface,
        };
        let (_view, cx) = cx.add_window_view(|_, _| harness);
        let on_trigger = point(px(10.0), px(10.0));
        let outside = point(px(500.0), px(400.0));

        cx.simulate_mouse_down(on_trigger, MouseButton::Left, Modifiers::none());
        assert!(handle.is_open(), "first trigger click should open");

        // The card's capture-phase `on_mouse_down_out` sees this click first;
        // without the trigger exemption it closes the menu and the trigger's
        // own handler reopens it.
        cx.simulate_mouse_down(on_trigger, MouseButton::Left, Modifiers::none());
        assert!(!handle.is_open(), "second trigger click should close");

        cx.simulate_mouse_down(on_trigger, MouseButton::Left, Modifiers::none());
        assert!(handle.is_open(), "trigger click after close should reopen");

        cx.simulate_mouse_down(outside, MouseButton::Left, Modifiers::none());
        assert!(!handle.is_open(), "click outside should dismiss");
    }

    #[gpui::test]
    fn popover_trigger_toggles(cx: &mut TestAppContext) {
        assert_trigger_toggles(Surface::Popover, cx);
    }

    #[gpui::test]
    fn dropdown_trigger_toggles(cx: &mut TestAppContext) {
        assert_trigger_toggles(Surface::Dropdown, cx);
    }

    #[gpui::test]
    fn context_menu_trigger_click_dismisses(cx: &mut TestAppContext) {
        let handle = cx.update(ContextMenuHandle::new);
        let harness = Harness {
            handle: handle.clone(),
            surface: Surface::Context,
        };
        let (_view, cx) = cx.add_window_view(|_, _| harness);
        let on_trigger = point(px(10.0), px(10.0));

        cx.update(|window, cx| handle.open_context_menu(window, cx));
        assert!(handle.is_open());
        cx.run_until_parked();
        cx.simulate_mouse_down(on_trigger, MouseButton::Left, Modifiers::none());
        assert!(!handle.is_open(), "a context-menu row click should dismiss");
    }

    fn assert_trigger_opens_from_keyboard(surface: Surface, cx: &mut TestAppContext) {
        let handle = cx.update(ContextMenuHandle::new);
        let harness = Harness {
            handle: handle.clone(),
            surface,
        };
        let (_view, cx) = cx.add_window_view(|_, _| harness);

        cx.run_until_parked();
        cx.update(|window, cx| {
            window.focus_next(cx);
            assert!(handle.trigger_focus.is_focused(window));
        });
        cx.simulate_keystrokes("shift-enter");
        assert!(!handle.is_open());
        cx.simulate_keystrokes("enter");
        assert!(handle.is_open(), "enter on the tab stop should open");
    }

    #[gpui::test]
    fn popover_trigger_is_keyboard_operable(cx: &mut TestAppContext) {
        assert_trigger_opens_from_keyboard(Surface::Popover, cx);
    }

    #[gpui::test]
    fn popover_descendant_space_does_not_toggle_trigger(cx: &mut TestAppContext) {
        let handle = cx.update(ContextMenuHandle::new);
        let descendant_focus = cx.update(|cx| cx.focus_handle());
        let harness = FocusedPopoverHarness {
            handle: handle.clone(),
            descendant_focus: descendant_focus.clone(),
        };
        let (_view, cx) = cx.add_window_view(|_, _| harness);

        cx.simulate_mouse_down(
            point(px(10.0), px(10.0)),
            MouseButton::Left,
            Modifiers::none(),
        );
        assert!(handle.is_open());
        cx.run_until_parked();
        cx.update(|window, cx| window.focus(&descendant_focus, cx));
        cx.simulate_keystrokes("space");

        assert!(
            handle.is_open(),
            "space from focused popover content must not toggle the trigger"
        );
    }

    #[gpui::test]
    fn dropdown_trigger_is_keyboard_operable(cx: &mut TestAppContext) {
        assert_trigger_opens_from_keyboard(Surface::Dropdown, cx);
    }

    #[gpui::test]
    fn dropdown_restores_focus_and_ignores_stale_requests(cx: &mut TestAppContext) {
        cx.update(super::init);
        let handle = cx.update(ContextMenuHandle::new);
        let other = cx.update(|cx| cx.focus_handle());
        let (_view, cx) = cx.add_window_view(|_, _| Harness {
            handle: handle.clone(),
            surface: Surface::Dropdown,
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.focus(handle.trigger_focus(), cx);
            handle.open_context_menu(window, cx);
            handle.close(window, cx);
        });
        for _ in 0..2 {
            cx.update(|window, cx| window.simulate_next_frame(cx));
        }
        cx.update(|window, _| assert!(handle.trigger_focus().is_focused(window)));
        cx.simulate_keystrokes("enter");
        for _ in 0..2 {
            cx.update(|window, cx| window.simulate_next_frame(cx));
        }
        cx.update(|window, _| assert!(handle.focus.is_focused(window)));
        cx.simulate_keystrokes("escape");
        assert!(!handle.is_open());
        cx.update(|window, cx| {
            assert!(handle.trigger_focus().is_focused(window));
            handle.open_context_menu(window, cx);
            window.focus(&other, cx);
        });
        for _ in 0..2 {
            cx.update(|window, cx| window.simulate_next_frame(cx));
        }
        cx.update(|window, cx| {
            handle.close(window, cx);
            assert!(other.is_focused(window));
        });
    }

    #[gpui::test]
    fn nested_popover_clicks_keep_parent_open_and_outside_closes_both(cx: &mut TestAppContext) {
        struct NestedHarness {
            parent: ContextMenuHandle,
            child: ContextMenuHandle,
            child_clicks: Rc<Cell<usize>>,
        }
        impl Render for NestedHarness {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                let child = self.child.clone();
                let child_clicks = self.child_clicks.clone();
                self.parent.attach_child(&child);
                div().size_full().child(popover(
                    div().w(px(120.0)).h(px(32.0)),
                    &self.parent,
                    MenuAlign::BelowLeft,
                    move |_, _, _| {
                        let child_clicks = child_clicks.clone();
                        div()
                            .w(px(200.0))
                            .h(px(80.0))
                            .child(popover(
                                div().w(px(100.0)).h(px(28.0)),
                                &child,
                                MenuAlign::BelowLeft,
                                move |_, _, _| {
                                    let child_clicks = child_clicks.clone();
                                    div()
                                        .w(px(220.0))
                                        .h(px(160.0))
                                        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                            child_clicks.set(child_clicks.get() + 1);
                                            cx.stop_propagation();
                                        })
                                        .into_any_element()
                                },
                            ))
                            .into_any_element()
                    },
                ))
            }
        }

        let parent = cx.update(ContextMenuHandle::new);
        let child = cx.update(ContextMenuHandle::new);
        let child_clicks = Rc::new(Cell::new(0));
        let (_view, cx) = cx.add_window_view(|_, _| NestedHarness {
            parent: parent.clone(),
            child: child.clone(),
            child_clicks: child_clicks.clone(),
        });

        // Open parent popover via its trigger at (0..120, 0..32).
        cx.simulate_mouse_down(
            point(px(10.0), px(10.0)),
            MouseButton::Left,
            Modifiers::none(),
        );
        assert!(parent.is_open());
        cx.run_until_parked();

        // Open child popover via its trigger inside parent at (0..100, 36..64).
        cx.simulate_mouse_down(
            point(px(20.0), px(45.0)),
            MouseButton::Left,
            Modifiers::none(),
        );
        assert!(parent.is_open());
        assert!(child.is_open());
        cx.run_until_parked();

        // Click inside child popover below parent's bottom edge (y = 140 > 116).
        cx.simulate_mouse_down(
            point(px(40.0), px(140.0)),
            MouseButton::Left,
            Modifiers::none(),
        );
        assert_eq!(child_clicks.get(), 1);
        assert!(parent.is_open(), "click inside child must keep parent open");
        assert!(child.is_open());

        // Click inside parent outside child (x = 150, y = 50 -> outside child's trigger & below y=68).
        cx.simulate_mouse_down(
            point(px(150.0), px(50.0)),
            MouseButton::Left,
            Modifiers::none(),
        );
        assert!(parent.is_open(), "click inside parent must keep parent open");
        assert!(!child.is_open(), "click outside child should dismiss child");

        // Reopen child, then click completely outside both.
        cx.simulate_mouse_down(
            point(px(20.0), px(45.0)),
            MouseButton::Left,
            Modifiers::none(),
        );
        assert!(child.is_open());
        cx.run_until_parked();
        cx.simulate_mouse_down(
            point(px(500.0), px(400.0)),
            MouseButton::Left,
            Modifiers::none(),
        );
        assert!(!parent.is_open());
        assert!(!child.is_open());
    }

    #[gpui::test]
    fn submenu_is_keyboard_operable(cx: &mut TestAppContext) {
        let handle = cx.update(ContextMenuHandle::new);
        let activated = Rc::new(Cell::new(false));
        let harness = SubmenuHarness {
            handle: handle.clone(),
            activated: activated.clone(),
        };
        let (_view, cx) = cx.add_window_view(|_, _| harness);

        cx.simulate_mouse_down(
            point(px(10.0), px(10.0)),
            MouseButton::Left,
            Modifiers::none(),
        );
        cx.run_until_parked();
        cx.update(|window, cx| window.focus(&handle.focus, cx));
        cx.simulate_keystrokes("down");
        cx.simulate_keystrokes("right");
        assert!(handle.state.borrow().submenu_focused);
        cx.simulate_keystrokes("enter");

        assert!(activated.get());
        assert!(!handle.is_open());
    }

    fn items() -> Vec<MenuItem> {
        vec![
            MenuItem::new("Copy", |_, _| {}),
            MenuItem::Separator,
            MenuItem::Separator,
            MenuItem::new("Revert", |_, _| {}),
        ]
    }

    #[test]
    fn separators_are_not_focusable() {
        assert_eq!(*focusable_indexes(&items()), vec![0, 3]);
    }

    #[test]
    fn submenus_are_focusable() {
        let items = vec![MenuItem::submenu_with_value("Grouping", "Updated", |_| {
            Vec::new()
        })];
        assert_eq!(*focusable_indexes(&items), vec![0]);
    }

    #[test]
    fn keyboard_navigation_wraps_at_both_ends() {
        let focusable = focusable_indexes(&items());
        // Two focusable entries at indexes 0 and 3: down from the last wraps to
        // the first, and up from the first wraps to the last.
        assert_eq!(next_highlight(&focusable, None, "down"), Some(0));
        assert_eq!(next_highlight(&focusable, Some(0), "down"), Some(3));
        assert_eq!(next_highlight(&focusable, Some(3), "down"), Some(0));
        assert_eq!(next_highlight(&focusable, None, "up"), Some(3));
        assert_eq!(next_highlight(&focusable, Some(0), "up"), Some(3));
        assert_eq!(next_highlight(&focusable, Some(0), "home"), Some(0));
        assert_eq!(next_highlight(&focusable, Some(0), "end"), Some(3));
        assert_eq!(next_highlight(&focusable, Some(0), "tab"), None);
        assert_eq!(next_highlight(&[], None, "down"), None);
    }
}
