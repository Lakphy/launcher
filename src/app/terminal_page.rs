//! Standalone Terminal page reachable from the home left sidebar.
//!
//! Hosts one or more daemon-backed terminal tabs,
//! with a scrollable tab strip in the top titlebar supporting drag-to-reorder,
//! colored collapsible tab groups, inline group renaming, middle-click close,
//! split panes (`Cmd+D` / `Cmd+Shift+D`, spatial navigation, zoom, drag resize),
//! quick new-tab creation in home or project directories, and standard terminal
//! shortcuts.

use std::ops::Range;
use std::path::{Path, PathBuf};

use gpui::{ClickEvent, actions, hsla};
use launcher_client::{Command, ResponsePayload, TerminalInfo};

use super::*;
use crate::platform::key_binding;
use crate::terminal::{TerminalCorners, TerminalViewEvent};

actions!(launcher_terminal_page, [CancelTerminalGroupRename]);

const TERMINAL_TAB_SCROLL_FADE_WIDTH: f32 = 24.0;
const MIN_SPLIT_RATIO: f32 = 0.15;
const MAX_SPLIT_RATIO: f32 = 0.85;
const KEYBOARD_SPLIT_RESIZE_STEP: f32 = 0.05;
const GROUP_RENAME_PARENT_CONTEXT: &str = "TerminalGroupRename";
const GROUP_RENAME_FIELD_CONTEXT: &str = "TerminalGroupRename > TextInput";

/// Keep focus tied to the tab or group, even when a drag changes its index.
fn terminal_strip_context_menu(
    element: Stateful<Div>,
    id: SharedString,
    handle: &ContextMenuHandle,
    items: impl Fn(&mut App) -> Vec<MenuItem> + 'static,
) -> AnyElement {
    let menu = handle.clone();
    let trigger =
        element
            .track_focus(handle.trigger_focus())
            .on_key_down(move |event, window, cx| {
                let modifiers = event.keystroke.modifiers;
                if event.keystroke.key == "f10"
                    && modifiers.shift
                    && !(modifiers.alt || modifiers.control || modifiers.platform)
                    && !menu.is_open()
                {
                    menu.open_context_menu(window, cx);
                    cx.stop_propagation();
                }
            });
    context_menu(trigger, id, handle, items)
}

/// Keep Escape inside the inline group rename field so it cancels the rename
/// rather than bubbling to window-level actions.
pub fn init(cx: &mut App) {
    cx.bind_keys([key_binding(
        "escape",
        CancelTerminalGroupRename,
        Some(GROUP_RENAME_FIELD_CONTEXT),
        cx,
    )]);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SplitAxis {
    /// Side-by-side (`Cmd+D`).
    Vertical,
    /// Stacked top-and-bottom (`Cmd+Shift+D`).
    Horizontal,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SplitDirection {
    Left,
    Right,
    Up,
    Down,
}

#[derive(Clone, Copy, Debug)]
struct NormalizedRect {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
}

impl NormalizedRect {
    const UNIT: Self = Self {
        x0: 0.0,
        y0: 0.0,
        x1: 1.0,
        y1: 1.0,
    };

    fn center_x(self) -> f32 {
        0.5 * (self.x0 + self.x1)
    }

    fn center_y(self) -> f32 {
        0.5 * (self.y0 + self.y1)
    }
}

pub(super) struct TerminalPane {
    pub(super) id: Uuid,
    pub(super) cwd: PathBuf,
    pub(super) view: Entity<TerminalView>,
}

pub(super) enum SplitNode {
    Leaf(TerminalPane),
    Split {
        id: Uuid,
        axis: SplitAxis,
        ratio: f32,
        bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
        first: Box<SplitNode>,
        second: Box<SplitNode>,
    },
}

enum RemovePaneResult {
    RemovedLast(TerminalPane),
    Removed {
        remaining: SplitNode,
        removed: TerminalPane,
        next_focus: Uuid,
    },
    NotFound(SplitNode),
}

impl SplitNode {
    fn leaf(pane: TerminalPane) -> Self {
        Self::Leaf(pane)
    }

    fn pane_count(&self) -> usize {
        match self {
            Self::Leaf(_) => 1,
            Self::Split { first, second, .. } => first.pane_count() + second.pane_count(),
        }
    }

    fn first_pane_id(&self) -> Uuid {
        match self {
            Self::Leaf(pane) => pane.id,
            Self::Split { first, .. } => first.first_pane_id(),
        }
    }

    fn pane(&self, id: Uuid) -> Option<&TerminalPane> {
        match self {
            Self::Leaf(pane) => (pane.id == id).then_some(pane),
            Self::Split { first, second, .. } => first.pane(id).or_else(|| second.pane(id)),
        }
    }

    fn for_each_pane(&self, f: &mut impl FnMut(&TerminalPane)) {
        match self {
            Self::Leaf(pane) => f(pane),
            Self::Split { first, second, .. } => {
                first.for_each_pane(f);
                second.for_each_pane(f);
            }
        }
    }

    fn into_panes(self, out: &mut Vec<TerminalPane>) {
        match self {
            Self::Leaf(pane) => out.push(pane),
            Self::Split { first, second, .. } => {
                first.into_panes(out);
                second.into_panes(out);
            }
        }
    }

    fn pane_ids_in_order(&self, out: &mut Vec<Uuid>) {
        match self {
            Self::Leaf(pane) => out.push(pane.id),
            Self::Split { first, second, .. } => {
                first.pane_ids_in_order(out);
                second.pane_ids_in_order(out);
            }
        }
    }

    fn contains_pane(&self, id: Uuid) -> bool {
        self.pane(id).is_some()
    }

    fn split_pane(&mut self, target_id: Uuid, axis: SplitAxis, new_pane: TerminalPane) -> bool {
        match self {
            Self::Leaf(existing) if existing.id == target_id => {
                let placeholder = TerminalPane {
                    id: Uuid::nil(),
                    cwd: PathBuf::new(),
                    view: existing.view.clone(),
                };
                let old = std::mem::replace(existing, placeholder);
                *self = Self::Split {
                    id: Uuid::new_v4(),
                    axis,
                    ratio: 0.5,
                    bounds: Rc::new(Cell::new(None)),
                    first: Box::new(Self::Leaf(old)),
                    second: Box::new(Self::Leaf(new_pane)),
                };
                true
            }
            Self::Leaf(_) => false,
            Self::Split { first, second, .. } => {
                if first.contains_pane(target_id) {
                    first.split_pane(target_id, axis, new_pane)
                } else {
                    second.split_pane(target_id, axis, new_pane)
                }
            }
        }
    }

    fn remove_pane(self, target_id: Uuid) -> RemovePaneResult {
        match self {
            Self::Leaf(pane) if pane.id == target_id => RemovePaneResult::RemovedLast(pane),
            Self::Leaf(pane) => RemovePaneResult::NotFound(Self::Leaf(pane)),
            Self::Split {
                id,
                axis,
                ratio,
                bounds,
                first,
                second,
            } => {
                if first.contains_pane(target_id) {
                    match first.remove_pane(target_id) {
                        RemovePaneResult::RemovedLast(removed) => {
                            let next_focus = second.first_pane_id();
                            RemovePaneResult::Removed {
                                remaining: *second,
                                removed,
                                next_focus,
                            }
                        }
                        RemovePaneResult::Removed {
                            remaining,
                            removed,
                            next_focus,
                        } => RemovePaneResult::Removed {
                            remaining: Self::Split {
                                id,
                                axis,
                                ratio,
                                bounds,
                                first: Box::new(remaining),
                                second,
                            },
                            removed,
                            next_focus,
                        },
                        RemovePaneResult::NotFound(first) => {
                            RemovePaneResult::NotFound(Self::Split {
                                id,
                                axis,
                                ratio,
                                bounds,
                                first: Box::new(first),
                                second,
                            })
                        }
                    }
                } else if second.contains_pane(target_id) {
                    match second.remove_pane(target_id) {
                        RemovePaneResult::RemovedLast(removed) => {
                            let next_focus = first.first_pane_id();
                            RemovePaneResult::Removed {
                                remaining: *first,
                                removed,
                                next_focus,
                            }
                        }
                        RemovePaneResult::Removed {
                            remaining,
                            removed,
                            next_focus,
                        } => RemovePaneResult::Removed {
                            remaining: Self::Split {
                                id,
                                axis,
                                ratio,
                                bounds,
                                first,
                                second: Box::new(remaining),
                            },
                            removed,
                            next_focus,
                        },
                        RemovePaneResult::NotFound(second) => {
                            RemovePaneResult::NotFound(Self::Split {
                                id,
                                axis,
                                ratio,
                                bounds,
                                first,
                                second: Box::new(second),
                            })
                        }
                    }
                } else {
                    RemovePaneResult::NotFound(Self::Split {
                        id,
                        axis,
                        ratio,
                        bounds,
                        first,
                        second,
                    })
                }
            }
        }
    }

    fn collect_rects(&self, rect: NormalizedRect, out: &mut Vec<(Uuid, NormalizedRect)>) {
        match self {
            Self::Leaf(pane) => out.push((pane.id, rect)),
            Self::Split {
                axis,
                ratio,
                first,
                second,
                ..
            } => {
                let (r1, r2) = match axis {
                    SplitAxis::Vertical => {
                        let mid = rect.x0 + (rect.x1 - rect.x0) * ratio;
                        (
                            NormalizedRect { x1: mid, ..rect },
                            NormalizedRect { x0: mid, ..rect },
                        )
                    }
                    SplitAxis::Horizontal => {
                        let mid = rect.y0 + (rect.y1 - rect.y0) * ratio;
                        (
                            NormalizedRect { y1: mid, ..rect },
                            NormalizedRect { y0: mid, ..rect },
                        )
                    }
                };
                first.collect_rects(r1, out);
                second.collect_rects(r2, out);
            }
        }
    }

    fn navigate_direction(&self, active_id: Uuid, direction: SplitDirection) -> Option<Uuid> {
        let mut rects = Vec::new();
        self.collect_rects(NormalizedRect::UNIT, &mut rects);
        navigate_rects(&rects, active_id, direction)
    }

    fn set_split_ratio(&mut self, split_id: Uuid, new_ratio: f32) -> bool {
        let clamped = new_ratio.clamp(MIN_SPLIT_RATIO, MAX_SPLIT_RATIO);
        match self {
            Self::Leaf(_) => false,
            Self::Split {
                id,
                ratio,
                first,
                second,
                ..
            } => {
                if *id == split_id {
                    if (*ratio - clamped).abs() > f32::EPSILON {
                        *ratio = clamped;
                        return true;
                    }
                    return false;
                }
                first.set_split_ratio(split_id, clamped)
                    || second.set_split_ratio(split_id, clamped)
            }
        }
    }

    /// Adjust the innermost split matching `axis` that contains `active_id`.
    fn resize_enclosing_split(&mut self, active_id: Uuid, axis: SplitAxis, delta: f32) -> bool {
        match self {
            Self::Leaf(_) => false,
            Self::Split {
                axis: node_axis,
                ratio,
                first,
                second,
                ..
            } => {
                let in_first = first.contains_pane(active_id);
                let in_second = !in_first && second.contains_pane(active_id);
                if !in_first && !in_second {
                    return false;
                }
                let child_resized = if in_first {
                    first.resize_enclosing_split(active_id, axis, delta)
                } else {
                    second.resize_enclosing_split(active_id, axis, delta)
                };
                if child_resized {
                    return true;
                }
                if *node_axis == axis {
                    let next = (*ratio + delta).clamp(MIN_SPLIT_RATIO, MAX_SPLIT_RATIO);
                    if (*ratio - next).abs() > f32::EPSILON {
                        *ratio = next;
                        return true;
                    }
                }
                false
            }
        }
    }

    fn equalize(&mut self) {
        if let Self::Split {
            ratio,
            first,
            second,
            ..
        } = self
        {
            *ratio = 0.5;
            first.equalize();
            second.equalize();
        }
    }
}

fn navigate_rects(
    rects: &[(Uuid, NormalizedRect)],
    active_id: Uuid,
    direction: SplitDirection,
) -> Option<Uuid> {
    let (_, current) = rects.iter().find(|(id, _)| *id == active_id)?;
    let eps = 0.001;
    let mut best: Option<(Uuid, f32, f32)> = None;

    for &(id, cand) in rects {
        if id == active_id {
            continue;
        }
        let (primary_gap, perp_overlap, perp_dist) = match direction {
            SplitDirection::Left => {
                if cand.x1 > current.x0 + eps {
                    continue;
                }
                let gap = (current.x0 - cand.x1).max(0.0);
                let overlap = (current.y1.min(cand.y1) - current.y0.max(cand.y0)).max(0.0);
                (gap, overlap, (current.center_y() - cand.center_y()).abs())
            }
            SplitDirection::Right => {
                if cand.x0 < current.x1 - eps {
                    continue;
                }
                let gap = (cand.x0 - current.x1).max(0.0);
                let overlap = (current.y1.min(cand.y1) - current.y0.max(cand.y0)).max(0.0);
                (gap, overlap, (current.center_y() - cand.center_y()).abs())
            }
            SplitDirection::Up => {
                if cand.y1 > current.y0 + eps {
                    continue;
                }
                let gap = (current.y0 - cand.y1).max(0.0);
                let overlap = (current.x1.min(cand.x1) - current.x0.max(cand.x0)).max(0.0);
                (gap, overlap, (current.center_x() - cand.center_x()).abs())
            }
            SplitDirection::Down => {
                if cand.y0 < current.y1 - eps {
                    continue;
                }
                let gap = (cand.y0 - current.y1).max(0.0);
                let overlap = (current.x1.min(cand.x1) - current.x0.max(cand.x0)).max(0.0);
                (gap, overlap, (current.center_x() - cand.center_x()).abs())
            }
        };
        // Prefer directly adjacent panes that overlap along the perpendicular axis.
        let score_a = primary_gap + if perp_overlap > eps { 0.0 } else { 10.0 };
        let score_b = perp_dist;
        let better = match best {
            None => true,
            Some((_, ba, bb)) => {
                score_a < ba - eps || ((score_a - ba).abs() <= eps && score_b < bb)
            }
        };
        if better {
            best = Some((id, score_a, score_b));
        }
    }
    best.map(|(id, _, _)| id)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TabGroupColor {
    Blue,
    Green,
    Amber,
    Purple,
    Rose,
    Teal,
    Gray,
}

impl TabGroupColor {
    const ALL: [Self; 7] = [
        Self::Blue,
        Self::Green,
        Self::Amber,
        Self::Purple,
        Self::Rose,
        Self::Teal,
        Self::Gray,
    ];

    fn from_cycle(index: usize) -> Self {
        Self::ALL[index % Self::ALL.len()]
    }

    fn hsla(self, is_dark: bool) -> Hsla {
        match (self, is_dark) {
            (Self::Blue, true) => hsla(211.0 / 360.0, 0.85, 0.62, 1.0),
            (Self::Blue, false) => hsla(211.0 / 360.0, 0.82, 0.48, 1.0),
            (Self::Green, true) => hsla(142.0 / 360.0, 0.64, 0.50, 1.0),
            (Self::Green, false) => hsla(142.0 / 360.0, 0.62, 0.38, 1.0),
            (Self::Amber, true) => hsla(36.0 / 360.0, 0.90, 0.56, 1.0),
            (Self::Amber, false) => hsla(34.0 / 360.0, 0.86, 0.44, 1.0),
            (Self::Purple, true) => hsla(268.0 / 360.0, 0.74, 0.66, 1.0),
            (Self::Purple, false) => hsla(268.0 / 360.0, 0.66, 0.52, 1.0),
            (Self::Rose, true) => hsla(346.0 / 360.0, 0.80, 0.62, 1.0),
            (Self::Rose, false) => hsla(346.0 / 360.0, 0.76, 0.48, 1.0),
            (Self::Teal, true) => hsla(176.0 / 360.0, 0.68, 0.48, 1.0),
            (Self::Teal, false) => hsla(176.0 / 360.0, 0.68, 0.36, 1.0),
            (Self::Gray, true) => hsla(220.0 / 360.0, 0.08, 0.58, 1.0),
            (Self::Gray, false) => hsla(220.0 / 360.0, 0.08, 0.46, 1.0),
        }
    }

    fn label(self) -> String {
        match self {
            Self::Blue => tr!("terminal.group_color_blue"),
            Self::Green => tr!("terminal.group_color_green"),
            Self::Amber => tr!("terminal.group_color_amber"),
            Self::Purple => tr!("terminal.group_color_purple"),
            Self::Rose => tr!("terminal.group_color_rose"),
            Self::Teal => tr!("terminal.group_color_teal"),
            Self::Gray => tr!("terminal.group_color_gray"),
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct TerminalTabGroup {
    pub(super) id: Uuid,
    pub(super) name: String,
    pub(super) color: TabGroupColor,
    pub(super) collapsed: bool,
}

pub(super) struct TerminalPageTab {
    pub(super) id: Uuid,
    pub(super) root: SplitNode,
    pub(super) active_pane: Uuid,
    pub(super) zoomed_pane: Option<Uuid>,
    pub(super) group_id: Option<Uuid>,
    close_focus: FocusHandle,
}

impl TerminalPageTab {
    fn new(pane: TerminalPane, group_id: Option<Uuid>, cx: &mut App) -> Self {
        let pane_id = pane.id;
        Self {
            id: Uuid::new_v4(),
            root: SplitNode::leaf(pane),
            active_pane: pane_id,
            zoomed_pane: None,
            group_id,
            close_focus: cx.focus_handle(),
        }
    }

    pub(super) fn active_pane_ref(&self) -> &TerminalPane {
        self.root
            .pane(self.active_pane)
            .or_else(|| self.root.pane(self.root.first_pane_id()))
            .expect("terminal tab always has at least one pane")
    }

    pub(super) fn pane_count(&self) -> usize {
        self.root.pane_count()
    }

    #[cfg(launcher_ghostty)]
    pub(super) fn visible_pane_ids(&self, out: &mut HashSet<Uuid>) {
        if let Some(zoomed) = self.zoomed_pane
            && self.root.contains_pane(zoomed)
        {
            out.insert(zoomed);
            return;
        }
        self.root.for_each_pane(&mut |pane| {
            out.insert(pane.id);
        });
    }
}

/// Drag payload for resizing a split divider inside a terminal tab.
#[derive(Clone)]
struct DraggedSplitDivider {
    split_id: Uuid,
    axis: SplitAxis,
    container_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
}

/// Drag payload for reordering a single terminal tab or moving it across groups.
#[derive(Clone)]
struct DraggedTerminalTab {
    tab_id: Uuid,
    source_index: usize,
    label: SharedString,
    group_color: Option<Hsla>,
}

/// Floating preview shown under the pointer while dragging a tab.
struct DraggedTabPreview {
    label: SharedString,
    group_color: Option<Hsla>,
}

impl Render for DraggedTabPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current(cx);
        div()
            .h(tokens::size::control_md())
            .max_w(px(200.0))
            .px(tokens::space::sm())
            .rounded(tokens::radius::sm())
            .border_1()
            .border_color(self.group_color.unwrap_or(theme.border_strong))
            .bg(theme.raised)
            .opacity(0.92)
            .shadow_md()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(icon(
                "icons/terminal.svg",
                tokens::size::ICON_SM,
                self.group_color.unwrap_or(theme.text),
            ))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(tokens::font::subhead())
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.text)
                    .child(self.label.clone()),
            )
    }
}

/// Drag payload for reordering an entire terminal tab group.
#[derive(Clone)]
struct DraggedTerminalGroup {
    group_id: Uuid,
    source_start: usize,
    name: SharedString,
    color: Hsla,
    count: usize,
}

/// Floating preview shown under the pointer while dragging a group pill.
struct DraggedGroupPreview {
    name: SharedString,
    color: Hsla,
    count: usize,
}

impl Render for DraggedGroupPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current(cx);
        div()
            .h(px(24.0))
            .max_w(px(180.0))
            .px(px(8.0))
            .rounded(tokens::radius::sm())
            .border_1()
            .border_color(self.color)
            .bg(theme.raised)
            .opacity(0.92)
            .shadow_md()
            .flex()
            .items_center()
            .gap(px(5.0))
            .child(
                div()
                    .size(px(7.0))
                    .flex_none()
                    .rounded_full()
                    .bg(self.color),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(tokens::font::caption())
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .child(self.name.clone()),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(tokens::font::caption())
                    .text_color(theme.text_tertiary)
                    .child(format!("{}", self.count)),
            )
    }
}

pub(super) struct TerminalPageState {
    pub(super) tabs: Vec<TerminalPageTab>,
    pub(super) groups: Vec<TerminalTabGroup>,
    pub(super) next_group_serial: usize,
    pub(super) active_tab: Option<usize>,
    pub(super) tabs_scroll_handle: ScrollHandle,
    pub(super) pending_tab_reveal: Option<usize>,
    pub(super) pending_focus: Option<Uuid>,
    pub(super) renaming_group: Option<Uuid>,
    pub(super) group_rename_input: Entity<TextInput>,
    pub(super) directory_terminals: QueryCache<PathBuf, Result<Vec<TerminalInfo>, String>>,
    pub(super) visible_directory_terminals:
        Option<(PathBuf, Arc<Result<Vec<TerminalInfo>, String>>)>,
}

impl TerminalPageState {
    pub(super) fn new(group_rename_input: Entity<TextInput>) -> Self {
        Self {
            tabs: Vec::new(),
            groups: Vec::new(),
            next_group_serial: 0,
            active_tab: None,
            tabs_scroll_handle: ScrollHandle::new(),
            pending_tab_reveal: None,
            pending_focus: None,
            renaming_group: None,
            group_rename_input,
            directory_terminals: QueryCache::new(4),
            visible_directory_terminals: None,
        }
    }

    pub(super) fn clear_directory_terminals(&mut self) {
        self.directory_terminals.clear();
        self.visible_directory_terminals = None;
    }

    /// Returns the current listing for `cwd`, or the previous listing for the
    /// same `cwd` while a refresh is in flight so the overview does not flicker
    /// back to zero. Never reuses another workspace's listing.
    pub(super) fn snapshot_directory_terminals(
        &self,
        cwd: &PathBuf,
    ) -> Option<Arc<Result<Vec<TerminalInfo>, String>>> {
        self.directory_terminals.peek(cwd).or_else(|| {
            self.visible_directory_terminals
                .as_ref()
                .filter(|(path, _)| path == cwd)
                .map(|(_, result)| Arc::clone(result))
        })
    }

    pub(super) fn active_tab_ref(&self) -> Option<&TerminalPageTab> {
        self.active_tab.and_then(|index| self.tabs.get(index))
    }

    pub(super) fn active_tab_mut(&mut self) -> Option<&mut TerminalPageTab> {
        self.active_tab.and_then(|index| self.tabs.get_mut(index))
    }

    pub(super) fn active_tab_id(&self) -> Option<Uuid> {
        self.active_tab_ref().map(|tab| tab.id)
    }

    pub(super) fn active_pane_id(&self) -> Option<Uuid> {
        self.active_tab_ref().map(|tab| tab.active_pane)
    }

    #[cfg(launcher_ghostty)]
    pub(super) fn visible_pane_ids(&self, out: &mut HashSet<Uuid>) {
        if let Some(tab) = self.active_tab_ref() {
            tab.visible_pane_ids(out);
        }
    }

    #[cfg(launcher_ghostty)]
    pub(super) fn view_by_id(&self, id: Uuid) -> Option<&Entity<TerminalView>> {
        self.tabs
            .iter()
            .find_map(|tab| tab.root.pane(id).map(|pane| &pane.view))
    }

    pub(super) fn locate_daemon_terminal(
        &self,
        daemon_id: Uuid,
        cx: &App,
    ) -> Option<(usize, Uuid)> {
        for (index, tab) in self.tabs.iter().enumerate() {
            let mut found = None;
            tab.root.for_each_pane(&mut |pane| {
                if found.is_none() && pane.view.read(cx).daemon_terminal_id() == daemon_id {
                    found = Some(pane.id);
                }
            });
            if let Some(pane_id) = found {
                return Some((index, pane_id));
            }
        }
        None
    }

    pub(super) fn for_each_view(&self, mut f: impl FnMut(&Entity<TerminalView>)) {
        for tab in &self.tabs {
            tab.root.for_each_pane(&mut |pane| f(&pane.view));
        }
    }

    fn group(&self, group_id: Uuid) -> Option<&TerminalTabGroup> {
        self.groups.iter().find(|group| group.id == group_id)
    }

    fn group_mut(&mut self, group_id: Uuid) -> Option<&mut TerminalTabGroup> {
        self.groups.iter_mut().find(|group| group.id == group_id)
    }

    fn group_range(&self, group_id: Uuid) -> Option<Range<usize>> {
        group_span_in_slice(&self.tabs, |tab| tab.group_id, group_id)
    }

    fn prune_empty_groups(&mut self) {
        self.groups
            .retain(|group| self.tabs.iter().any(|tab| tab.group_id == Some(group.id)));
        if let Some(renaming) = self.renaming_group
            && self.group(renaming).is_none()
        {
            self.renaming_group = None;
        }
    }

    fn restore_active_by_id(&mut self, active_id: Option<Uuid>) {
        self.active_tab = active_id
            .and_then(|id| self.tabs.iter().position(|tab| tab.id == id))
            .or_else(|| (!self.tabs.is_empty()).then_some(0));
    }
}

/// Find the contiguous `[start, end)` range of a group in a tab list.
fn group_span_in_slice<T>(
    items: &[T],
    group_of: impl Fn(&T) -> Option<Uuid>,
    group_id: Uuid,
) -> Option<Range<usize>> {
    let start = items
        .iter()
        .position(|item| group_of(item) == Some(group_id))?;
    let end = items
        .iter()
        .rposition(|item| group_of(item) == Some(group_id))?
        + 1;
    Some(start..end)
}

/// Reorder one item onto another item's position, inheriting the target's group
/// membership so every group remains a contiguous slice.
fn reorder_item_to_target<T>(
    items: &mut Vec<T>,
    id_of: impl Fn(&T) -> Uuid,
    group_of: impl Fn(&T) -> Option<Uuid>,
    set_group: impl Fn(&mut T, Option<Uuid>),
    dragged_id: Uuid,
    target_id: Uuid,
) -> Option<usize> {
    if dragged_id == target_id {
        return None;
    }
    let from = items.iter().position(|item| id_of(item) == dragged_id)?;
    let target_index = items.iter().position(|item| id_of(item) == target_id)?;
    let target_group = group_of(&items[target_index]);
    let mut moved = items.remove(from);
    set_group(&mut moved, target_group);
    let insert_at = target_index.min(items.len());
    items.insert(insert_at, moved);
    Some(insert_at)
}

/// Move one item into a group's contiguous block (at its trailing edge).
fn move_item_into_group<T>(
    items: &mut Vec<T>,
    id_of: impl Fn(&T) -> Uuid,
    group_of: impl Fn(&T) -> Option<Uuid>,
    set_group: impl Fn(&mut T, Option<Uuid>),
    tab_id: Uuid,
    group_id: Uuid,
) -> Option<usize> {
    let from = items.iter().position(|item| id_of(item) == tab_id)?;
    if group_of(&items[from]) == Some(group_id) {
        return Some(from);
    }
    let mut moved = items.remove(from);
    let insert_at = group_span_in_slice(items, &group_of, group_id)
        .map(|span| span.end)
        .unwrap_or_else(|| from.min(items.len()));
    set_group(&mut moved, Some(group_id));
    items.insert(insert_at, moved);
    Some(insert_at)
}

/// Detach one item from its current group without splitting remaining group members.
fn detach_item_from_group<T>(
    items: &mut Vec<T>,
    id_of: impl Fn(&T) -> Uuid,
    group_of: impl Fn(&T) -> Option<Uuid>,
    set_group: impl Fn(&mut T, Option<Uuid>),
    tab_id: Uuid,
) -> Option<usize> {
    let from = items.iter().position(|item| id_of(item) == tab_id)?;
    let old_group = group_of(&items[from])?;
    let mut moved = items.remove(from);
    set_group(&mut moved, None);
    let insert_at = group_span_in_slice(items, &group_of, old_group)
        .map(|span| span.end)
        .unwrap_or_else(|| from.min(items.len()));
    items.insert(insert_at, moved);
    Some(insert_at)
}

/// Move one item to the end of the strip as an ungrouped tab.
fn move_item_to_end_ungrouped<T>(
    items: &mut Vec<T>,
    id_of: impl Fn(&T) -> Uuid,
    set_group: impl Fn(&mut T, Option<Uuid>),
    tab_id: Uuid,
) -> Option<usize> {
    let from = items.iter().position(|item| id_of(item) == tab_id)?;
    let mut moved = items.remove(from);
    set_group(&mut moved, None);
    let insert_at = items.len();
    items.push(moved);
    Some(insert_at)
}

/// Move an entire contiguous group block relative to a target block without
/// splitting any group.
fn move_group_block<T>(
    items: &mut Vec<T>,
    group_of: impl Fn(&T) -> Option<Uuid>,
    dragged_group: Uuid,
    target_block: Option<Range<usize>>,
) -> Option<usize> {
    let src = group_span_in_slice(items, &group_of, dragged_group)?;
    if let Some(ref dst) = target_block
        && src.start <= dst.start
        && dst.end <= src.end
    {
        return None;
    }
    let moving_right = match &target_block {
        Some(dst) => src.start < dst.start,
        None => true,
    };
    let raw_insert = match target_block {
        Some(dst) => {
            if moving_right {
                dst.end
            } else {
                dst.start
            }
        }
        None => items.len(),
    };
    let len = src.len();
    let block: Vec<T> = items.drain(src.clone()).collect();
    let insert_at = if raw_insert > src.start {
        raw_insert.saturating_sub(len)
    } else {
        raw_insert
    }
    .min(items.len());
    items.splice(insert_at..insert_at, block);
    Some(insert_at)
}

fn active_tab_after_close(
    active: Option<usize>,
    removed: usize,
    remaining: usize,
) -> Option<usize> {
    let last = remaining.checked_sub(1)?;
    let active = active?;
    let next = if active > removed {
        active - 1
    } else if active == removed {
        removed.min(last)
    } else {
        active
    };
    Some(next.min(last))
}

fn step_tab_index(active: Option<usize>, len: usize, delta: isize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let current = active.unwrap_or(0).min(len - 1) as isize;
    let next = (current + delta).rem_euclid(len as isize) as usize;
    Some(next)
}

/// 1..=8 map directly to their 0-based slot; 9 jumps to the last tab, matching
/// macOS Terminal, Ghostty, and browser conventions.
fn resolve_tab_select_index(one_based_slot: usize, tab_count: usize) -> Option<usize> {
    if tab_count == 0 || one_based_slot == 0 {
        return None;
    }
    if one_based_slot == 9 {
        return Some(tab_count - 1);
    }
    let index = one_based_slot - 1;
    (index < tab_count).then_some(index)
}

fn fallback_tab_label(cwd: &Path, home: Option<&Path>) -> String {
    if home.is_some_and(|home| home == cwd) {
        return "~".to_owned();
    }
    cwd.file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| tr!("right_panel.terminal"))
}

fn terminal_tab_fade_safe_offset(
    current_offset: Pixels,
    max_offset: Pixels,
    item_left: Pixels,
    item_right: Pixels,
    viewport_left: Pixels,
    viewport_right: Pixels,
) -> Pixels {
    let inset = px(TERMINAL_TAB_SCROLL_FADE_WIDTH);
    let mut offset = current_offset;
    let visible_left = item_left + offset;
    let visible_right = item_right + offset;
    if visible_left < viewport_left + inset {
        offset += viewport_left + inset - visible_left;
    } else if visible_right > viewport_right - inset {
        offset -= visible_right - (viewport_right - inset);
    }
    offset.clamp(-max_offset, px(0.0))
}

fn terminal_tab_scroll_reveal_guard(
    scroll_handle: ScrollHandle,
    item_index: usize,
    launcher: WeakEntity<Launcher>,
) -> impl IntoElement {
    canvas(
        move |_, window, _| {
            if let Some(item) = scroll_handle.bounds_for_item(item_index) {
                let viewport = scroll_handle.bounds();
                let offset = scroll_handle.offset();
                let safe_offset = terminal_tab_fade_safe_offset(
                    offset.x,
                    scroll_handle.max_offset().x,
                    item.left(),
                    item.right(),
                    viewport.left(),
                    viewport.right(),
                );
                if safe_offset != offset.x {
                    scroll_handle.set_offset(point(safe_offset, offset.y));
                }
            }

            window.on_next_frame(move |_, cx| {
                let _ = launcher.update(cx, |this, cx| {
                    if this.terminal_page.pending_tab_reveal == Some(item_index) {
                        this.terminal_page.pending_tab_reveal = None;
                        cx.notify();
                    }
                });
            });
        },
        |_, _, _, _| {},
    )
    .absolute()
    .size_full()
}

impl Launcher {
    #[cfg(launcher_ghostty)]
    pub(super) fn terminal_view_by_id(&self, id: Uuid) -> Option<&Entity<TerminalView>> {
        self.right_panel_terminals
            .get(&id)
            .or_else(|| self.terminal_page.view_by_id(id))
    }

    pub(super) fn has_open_daemon_terminal(&self, daemon_id: Uuid, cx: &App) -> bool {
        self.right_panel_terminals
            .values()
            .any(|view| view.read(cx).daemon_terminal_id() == daemon_id)
            || self
                .terminal_page
                .locate_daemon_terminal(daemon_id, cx)
                .is_some()
    }

    pub(super) fn active_terminal_tab_has_splits(&self) -> bool {
        self.terminal_page
            .active_tab_ref()
            .is_some_and(|tab| tab.pane_count() > 1 && tab.zoomed_pane.is_none())
    }

    fn terminal_page_default_cwd(&self) -> PathBuf {
        if let Some(home) = &self.home_directory {
            return home.clone();
        }
        if let Some(workspace) = self.selected_workspace_path() {
            return workspace.to_path_buf();
        }
        if let Some(project) = self
            .state
            .projects
            .iter()
            .find(|project| !project.is_projectless())
            .or_else(|| self.state.projects.first())
        {
            return project.path.clone();
        }
        PathBuf::from(".")
    }

    fn terminal_page_new_tab_cwd(&self) -> PathBuf {
        self.terminal_page
            .active_tab_ref()
            .map(|tab| tab.active_pane_ref().cwd.clone())
            .unwrap_or_else(|| self.terminal_page_default_cwd())
    }

    pub(super) fn ensure_terminal_page_open(&mut self, cx: &mut Context<Self>) {
        if self.terminal_page.tabs.is_empty() {
            let cwd = self.terminal_page_default_cwd();
            self.open_terminal_page_tab(cwd, cx);
        } else {
            self.terminal_page.pending_focus = self.terminal_page.active_pane_id();
        }
    }

    pub(super) fn build_daemon_terminal(
        &mut self,
        cwd: PathBuf,
        id: Uuid,
        existing_runtime: Option<Uuid>,
        tab_focus: Option<FocusHandle>,
        cx: &mut Context<Self>,
    ) -> Entity<TerminalView> {
        self.terminal_page.directory_terminals.invalidate(&cwd);
        let view = cx.new(|cx| {
            TerminalView::new(
                cwd,
                id,
                existing_runtime,
                self.daemon.clone(),
                tab_focus,
                cx,
            )
        });
        // Ghostty notifies only on metadata changes. The GPUI renderer sends
        // a separate metadata event so grid updates stay in its own view.
        #[cfg(launcher_ghostty)]
        cx.observe(&view, |_, _, cx| cx.notify()).detach();
        cx.subscribe(&view, |this, view, event: &TerminalViewEvent, cx| {
            #[cfg(not(launcher_ghostty))]
            if matches!(event, TerminalViewEvent::Metadata) {
                cx.notify();
            }
            if let TerminalViewEvent::OpenLink(target) = event {
                let base = view.read(cx).working_directory().to_owned();
                if !this.open_transcript_link_from(target, Some(base), cx) {
                    cx.open_url(target);
                }
            }
        })
        .detach();
        view
    }

    fn build_terminal_pane(
        &mut self,
        cwd: PathBuf,
        existing: Option<(Uuid, Uuid)>,
        cx: &mut Context<Self>,
    ) -> Option<TerminalPane> {
        let (id, existing_runtime) = match existing {
            Some((terminal_id, runtime_id)) => (terminal_id, Some(runtime_id)),
            None => (Uuid::new_v4(), None),
        };
        let view = self.build_daemon_terminal(cwd.clone(), id, existing_runtime, None, cx);
        cx.subscribe(
            &view,
            move |this: &mut Self, _, event: &TerminalViewEvent, cx| {
                if *event == TerminalViewEvent::Focused {
                    this.mark_terminal_pane_active(id, cx);
                }
            },
        )
        .detach();

        Some(TerminalPane { id, cwd, view })
    }

    fn mark_terminal_pane_active(&mut self, pane_id: Uuid, cx: &mut Context<Self>) {
        if let Some(tab) = self.terminal_page.active_tab_mut()
            && tab.root.contains_pane(pane_id)
            && tab.active_pane != pane_id
        {
            tab.active_pane = pane_id;
            cx.notify();
        }
    }

    fn teardown_terminal_pane(
        &mut self,
        pane: TerminalPane,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.terminal_page.directory_terminals.invalidate(&pane.cwd);
        #[cfg(launcher_ghostty)]
        {
            if self.visible_terminals.remove(&pane.id) {
                pane.view
                    .update(cx, |view, cx| view.set_visible(false, window, cx));
            }
        }
        #[cfg(not(launcher_ghostty))]
        let _ = (window, cx);
        drop(pane);
    }

    pub(super) fn open_terminal_page_tab(&mut self, cwd: PathBuf, cx: &mut Context<Self>) {
        self.open_terminal_page_tab_at(cwd, None, None, cx);
    }

    fn open_terminal_page_tab_at(
        &mut self,
        cwd: PathBuf,
        group_id: Option<Uuid>,
        insert_at: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        let Some(pane) = self.build_terminal_pane(cwd, None, cx) else {
            return;
        };
        let pane_id = pane.id;

        let index = if let Some(group_id) = group_id {
            if let Some(group) = self.terminal_page.group_mut(group_id) {
                group.collapsed = false;
            }
            insert_at
                .or_else(|| {
                    self.terminal_page
                        .group_range(group_id)
                        .map(|span| span.end)
                })
                .unwrap_or(self.terminal_page.tabs.len())
                .min(self.terminal_page.tabs.len())
        } else {
            insert_at
                .unwrap_or(self.terminal_page.tabs.len())
                .min(self.terminal_page.tabs.len())
        };

        self.terminal_page
            .tabs
            .insert(index, TerminalPageTab::new(pane, group_id, cx));
        self.terminal_page.active_tab = Some(index);
        self.terminal_page.pending_tab_reveal = Some(self.visual_strip_index_for_tab(index));
        self.terminal_page.pending_focus = Some(pane_id);
        cx.notify();
    }

    fn attach_terminal_page_session(&mut self, info: &TerminalInfo, cx: &mut Context<Self>) {
        if let Some((index, pane_id)) = self
            .terminal_page
            .locate_daemon_terminal(info.terminal_id, cx)
        {
            if let Some(group_id) = self.terminal_page.tabs[index].group_id
                && let Some(group) = self.terminal_page.group_mut(group_id)
            {
                group.collapsed = false;
            }
            self.terminal_page.tabs[index].active_pane = pane_id;
            self.terminal_page.tabs[index].zoomed_pane = None;
            self.terminal_page.active_tab = Some(index);
            self.terminal_page.pending_tab_reveal = Some(self.visual_strip_index_for_tab(index));
            self.terminal_page.pending_focus = Some(pane_id);
            cx.notify();
            return;
        }
        if self.has_open_daemon_terminal(info.terminal_id, cx) {
            self.show_toast(tr!("right_panel.terminal_open_elsewhere"));
            return;
        }
        let Some(pane) = self.build_terminal_pane(
            info.cwd.clone(),
            Some((info.terminal_id, info.runtime_id)),
            cx,
        ) else {
            return;
        };
        let pane_id = pane.id;
        let index = self.terminal_page.tabs.len();
        self.terminal_page
            .tabs
            .push(TerminalPageTab::new(pane, None, cx));
        self.terminal_page.active_tab = Some(index);
        self.terminal_page.pending_tab_reveal = Some(self.visual_strip_index_for_tab(index));
        self.terminal_page.pending_focus = Some(pane_id);
        cx.notify();
    }

    pub(super) fn supports_terminal_v2(&self) -> bool {
        self.daemon
            .client()
            .daemon_info()
            .capabilities
            .iter()
            .any(|cap| cap == "terminalV2")
    }

    pub(super) fn invalidate_revealed_workspace_terminals(&mut self) {
        if let Some(path) = self.selected_workspace_path().map(Path::to_owned)
            && !self.terminal_page.directory_terminals.is_loading(&path)
        {
            self.terminal_page.directory_terminals.invalidate(&path);
        }
    }

    /// Non-blocking cache read for the right panel overview: returns immediately
    /// when cached or already in flight, and spawns one background RPC on miss.
    pub(super) fn request_directory_terminals(&mut self, cwd: PathBuf, cx: &mut Context<Self>) {
        let client = self.daemon.client();
        if client.is_disconnected() || !self.supports_terminal_v2() {
            return;
        }
        match self.terminal_page.directory_terminals.read(&cwd) {
            Query::Ready(result) => {
                self.terminal_page.visible_directory_terminals = Some((cwd, result));
            }
            Query::Pending => {}
            Query::Missing(token) => self.spawn_directory_terminals_fetch(cwd, token, cx),
        }
    }

    pub(super) fn refresh_terminal_page_directory(&mut self, cwd: PathBuf, cx: &mut Context<Self>) {
        if self.terminal_page.directory_terminals.is_loading(&cwd) {
            return;
        }
        self.terminal_page.directory_terminals.invalidate(&cwd);
        let Query::Missing(token) = self.terminal_page.directory_terminals.read(&cwd) else {
            return;
        };
        self.spawn_directory_terminals_fetch(cwd, token, cx);
        cx.notify();
    }

    fn spawn_directory_terminals_fetch(
        &self,
        cwd: PathBuf,
        token: crate::query::FetchToken<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let origin = self.daemon.client();
        let request_client = origin.clone();
        let request_cwd = cwd.clone();
        cx.spawn(async move |weak, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    if !request_client
                        .daemon_info()
                        .capabilities
                        .iter()
                        .any(|cap| cap == "terminalV2")
                    {
                        return Err(tr!("right_panel.terminal_unsupported"));
                    }
                    match request_client.request(
                        Uuid::nil(),
                        Uuid::nil(),
                        Command::ListTerminals { cwd: request_cwd },
                    ) {
                        Ok(ResponsePayload::TerminalList { terminals }) => Ok(terminals),
                        Err(error) => Err(error.to_string()),
                        _ => Err(tr!("terminal.transport_failed")),
                    }
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if !origin.same_connection(&this.daemon.client()) {
                    this.terminal_page.directory_terminals.abandon(token);
                    return;
                }
                if this
                    .terminal_page
                    .directory_terminals
                    .fulfill(token, result)
                {
                    if let Some(snapshot) = this.terminal_page.directory_terminals.peek(&cwd) {
                        this.terminal_page.visible_directory_terminals = Some((cwd, snapshot));
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn select_terminal_page_tab(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.terminal_page.tabs.get(index) else {
            return;
        };
        let pane_id = tab.active_pane;
        let group_id = tab.group_id;
        let focus = tab.active_pane_ref().view.read(cx).focus_handle(cx);
        if let Some(group_id) = group_id
            && let Some(group) = self.terminal_page.group_mut(group_id)
        {
            group.collapsed = false;
        }
        self.terminal_page.active_tab = Some(index);
        self.terminal_page.pending_tab_reveal = Some(self.visual_strip_index_for_tab(index));
        self.terminal_page.pending_focus = Some(pane_id);
        window.focus(&focus, cx);
        cx.notify();
    }

    /// Closes the focused split pane in the active tab (`Cmd+W`). When only
    /// one pane remains in the tab, closes the tab itself.
    pub(super) fn close_active_terminal_pane_or_tab(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(active_index) = self.terminal_page.active_tab else {
            crate::platform::hide_window(window);
            return;
        };
        let Some(tab) = self.terminal_page.tabs.get(active_index) else {
            crate::platform::hide_window(window);
            return;
        };
        if tab.pane_count() <= 1 {
            self.close_terminal_page_tab(active_index, window, cx);
            return;
        }
        let target_pane = tab.active_pane;
        self.close_terminal_pane(active_index, target_pane, window, cx);
    }

    fn close_terminal_pane(
        &mut self,
        tab_index: usize,
        pane_id: Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.terminal_page.tabs.get_mut(tab_index) else {
            return;
        };
        let placeholder_view = tab.active_pane_ref().view.clone();
        let placeholder = SplitNode::leaf(TerminalPane {
            id: Uuid::nil(),
            cwd: PathBuf::new(),
            view: placeholder_view,
        });
        let root = std::mem::replace(&mut tab.root, placeholder);
        match root.remove_pane(pane_id) {
            RemovePaneResult::RemovedLast(removed) => {
                // Put it back temporarily and delegate to full tab close.
                tab.root = SplitNode::leaf(removed);
                self.close_terminal_page_tab(tab_index, window, cx);
            }
            RemovePaneResult::Removed {
                remaining,
                removed,
                next_focus,
            } => {
                tab.root = remaining;
                if tab.active_pane == pane_id {
                    tab.active_pane = next_focus;
                }
                if tab.zoomed_pane == Some(pane_id) || tab.pane_count() <= 1 {
                    tab.zoomed_pane = None;
                }
                let focus_pane_id = tab.active_pane;
                self.teardown_terminal_pane(removed, window, cx);
                self.terminal_page.pending_focus = Some(focus_pane_id);
                self.focus_active_terminal_page_tab(window, cx);
                cx.notify();
            }
            RemovePaneResult::NotFound(root) => {
                tab.root = root;
            }
        }
    }

    pub(super) fn close_terminal_page_tab(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if index >= self.terminal_page.tabs.len() {
            return;
        }
        let removed = self.terminal_page.tabs.remove(index);
        let close_focused = removed.close_focus.is_focused(window);
        let mut panes = Vec::new();
        removed.root.into_panes(&mut panes);
        for pane in panes {
            self.teardown_terminal_pane(pane, window, cx);
        }
        self.terminal_page.prune_empty_groups();

        let closed_active = self.terminal_page.active_tab == Some(index);
        let next = active_tab_after_close(
            self.terminal_page.active_tab,
            index,
            self.terminal_page.tabs.len(),
        );
        self.terminal_page.active_tab = next;
        if let Some(next_index) = next {
            if closed_active
                && let Some(group_id) = self.terminal_page.tabs[next_index].group_id
                && let Some(group) = self.terminal_page.group_mut(group_id)
            {
                group.collapsed = false;
            }
            self.terminal_page.pending_tab_reveal =
                Some(self.visual_strip_index_for_tab(next_index));
            if closed_active || close_focused {
                self.focus_active_terminal_page_tab(window, cx);
            }
        } else {
            self.terminal_page.pending_tab_reveal = None;
            self.terminal_page.pending_focus = None;
            window.focus(&self.page_focus, cx);
        }
        cx.notify();
    }

    fn close_other_terminal_page_tabs(
        &mut self,
        keep_id: Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut i = 0;
        while i < self.terminal_page.tabs.len() {
            if self.terminal_page.tabs[i].id == keep_id {
                i += 1;
            } else {
                let removed = self.terminal_page.tabs.remove(i);
                let mut panes = Vec::new();
                removed.root.into_panes(&mut panes);
                for pane in panes {
                    self.teardown_terminal_pane(pane, window, cx);
                }
            }
        }
        self.terminal_page.prune_empty_groups();
        self.terminal_page.restore_active_by_id(Some(keep_id));
        if let Some(active) = self.terminal_page.active_tab {
            if let Some(group_id) = self.terminal_page.tabs[active].group_id
                && let Some(group) = self.terminal_page.group_mut(group_id)
            {
                group.collapsed = false;
            }
            self.focus_active_terminal_page_tab(window, cx);
        }
        cx.notify();
    }

    // ── Split Pane Operations ──────────────────────────────────────────────

    fn split_active_terminal_pane(
        &mut self,
        axis: SplitAxis,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(active_index) = self.terminal_page.active_tab else {
            let cwd = self.terminal_page_default_cwd();
            self.open_terminal_page_tab(cwd, cx);
            self.focus_active_terminal_page_tab(window, cx);
            return;
        };
        let Some((target_pane_id, cwd)) = self.terminal_page.tabs.get(active_index).map(|tab| {
            let active = tab.active_pane_ref();
            (active.id, active.cwd.clone())
        }) else {
            return;
        };

        let Some(new_pane) = self.build_terminal_pane(cwd, None, cx) else {
            return;
        };
        let new_pane_id = new_pane.id;
        let new_focus = new_pane.view.read(cx).focus_handle(cx);

        if let Some(tab) = self.terminal_page.tabs.get_mut(active_index)
            && tab.root.split_pane(target_pane_id, axis, new_pane)
        {
            tab.active_pane = new_pane_id;
            tab.zoomed_pane = None;
            self.terminal_page.pending_focus = Some(new_pane_id);
            window.focus(&new_focus, cx);
            cx.notify();
        }
    }

    fn focus_split_pane_direction(
        &mut self,
        direction: SplitDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.terminal_page.active_tab_mut() else {
            return;
        };
        if tab.zoomed_pane.is_some() {
            return;
        }
        if let Some(next_id) = tab.root.navigate_direction(tab.active_pane, direction) {
            tab.active_pane = next_id;
            self.terminal_page.pending_focus = Some(next_id);
            self.focus_active_terminal_page_tab(window, cx);
            cx.notify();
        }
    }

    pub(super) fn cycle_terminal_split_pane(
        &mut self,
        delta: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.terminal_page.active_tab_mut() else {
            return;
        };
        if tab.zoomed_pane.is_some() {
            return;
        }
        let mut ids = Vec::new();
        tab.root.pane_ids_in_order(&mut ids);
        if ids.len() <= 1 {
            return;
        }
        let current = ids
            .iter()
            .position(|&id| id == tab.active_pane)
            .unwrap_or(0) as isize;
        let next = (current + delta).rem_euclid(ids.len() as isize) as usize;
        let next_id = ids[next];
        tab.active_pane = next_id;
        self.terminal_page.pending_focus = Some(next_id);
        self.focus_active_terminal_page_tab(window, cx);
        cx.notify();
    }

    fn toggle_active_pane_zoom(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.terminal_page.active_tab_mut() else {
            return;
        };
        if tab.pane_count() <= 1 {
            tab.zoomed_pane = None;
            return;
        }
        tab.zoomed_pane = if tab.zoomed_pane.is_some() {
            None
        } else {
            Some(tab.active_pane)
        };
        let active_id = tab.active_pane;
        self.terminal_page.pending_focus = Some(active_id);
        self.focus_active_terminal_page_tab(window, cx);
        cx.notify();
    }

    fn resize_active_split(&mut self, axis: SplitAxis, delta: f32, cx: &mut Context<Self>) {
        let Some(tab) = self.terminal_page.active_tab_mut() else {
            return;
        };
        if tab.zoomed_pane.is_some() {
            return;
        }
        if tab
            .root
            .resize_enclosing_split(tab.active_pane, axis, delta)
        {
            cx.notify();
        }
    }

    fn equalize_active_splits(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.terminal_page.active_tab_mut() else {
            return;
        };
        if tab.pane_count() > 1 {
            tab.root.equalize();
            cx.notify();
        }
    }

    fn set_split_ratio(&mut self, split_id: Uuid, ratio: f32, cx: &mut Context<Self>) {
        if let Some(tab) = self.terminal_page.active_tab_mut()
            && tab.root.set_split_ratio(split_id, ratio)
        {
            cx.notify();
        }
    }

    // ── Tab Reordering & Grouping ──────────────────────────────────────────

    fn allocate_terminal_group(&mut self) -> TerminalTabGroup {
        let serial = self.terminal_page.next_group_serial;
        self.terminal_page.next_group_serial += 1;
        TerminalTabGroup {
            id: Uuid::new_v4(),
            name: tr!("terminal.group_default_name", index = serial + 1),
            color: TabGroupColor::from_cycle(serial),
            collapsed: false,
        }
    }

    fn create_group_for_tab(&mut self, tab_id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        let active_id = self.terminal_page.active_tab_id();
        let _ = detach_item_from_group(
            &mut self.terminal_page.tabs,
            |tab| tab.id,
            |tab| tab.group_id,
            |tab, group| tab.group_id = group,
            tab_id,
        );
        let Some(index) = self
            .terminal_page
            .tabs
            .iter()
            .position(|tab| tab.id == tab_id)
        else {
            return;
        };
        let group = self.allocate_terminal_group();
        let group_id = group.id;
        self.terminal_page.groups.push(group);
        self.terminal_page.tabs[index].group_id = Some(group_id);
        self.terminal_page.prune_empty_groups();
        self.terminal_page.restore_active_by_id(active_id);
        self.begin_terminal_group_rename(group_id, window, cx);
    }

    fn create_new_terminal_group_with_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cwd = self.terminal_page_new_tab_cwd();
        let group = self.allocate_terminal_group();
        let group_id = group.id;
        self.terminal_page.groups.push(group);
        self.open_terminal_page_tab_at(cwd, Some(group_id), None, cx);
        self.begin_terminal_group_rename(group_id, window, cx);
    }

    fn assign_tab_to_group(&mut self, tab_id: Uuid, group_id: Uuid, cx: &mut Context<Self>) {
        if self.terminal_page.group(group_id).is_none() {
            return;
        }
        let active_id = self.terminal_page.active_tab_id();
        if let Some(new_index) = move_item_into_group(
            &mut self.terminal_page.tabs,
            |tab| tab.id,
            |tab| tab.group_id,
            |tab, group| tab.group_id = group,
            tab_id,
            group_id,
        ) {
            if let Some(group) = self.terminal_page.group_mut(group_id) {
                group.collapsed = false;
            }
            self.terminal_page.prune_empty_groups();
            self.terminal_page.restore_active_by_id(active_id);
            self.terminal_page.pending_tab_reveal =
                Some(self.visual_strip_index_for_tab(new_index));
            cx.notify();
        }
    }

    fn remove_tab_from_group(&mut self, tab_id: Uuid, cx: &mut Context<Self>) {
        let active_id = self.terminal_page.active_tab_id();
        if detach_item_from_group(
            &mut self.terminal_page.tabs,
            |tab| tab.id,
            |tab| tab.group_id,
            |tab, group| tab.group_id = group,
            tab_id,
        )
        .is_some()
        {
            self.terminal_page.prune_empty_groups();
            self.terminal_page.restore_active_by_id(active_id);
            cx.notify();
        }
    }

    fn drop_tab_onto_tab(&mut self, dragged_id: Uuid, target_id: Uuid, cx: &mut Context<Self>) {
        let active_id = self.terminal_page.active_tab_id();
        if let Some(new_index) = reorder_item_to_target(
            &mut self.terminal_page.tabs,
            |tab| tab.id,
            |tab| tab.group_id,
            |tab, group| tab.group_id = group,
            dragged_id,
            target_id,
        ) {
            if let Some(group_id) = self.terminal_page.tabs[new_index].group_id
                && let Some(group) = self.terminal_page.group_mut(group_id)
            {
                group.collapsed = false;
            }
            self.terminal_page.prune_empty_groups();
            self.terminal_page.restore_active_by_id(active_id);
            self.terminal_page.pending_tab_reveal =
                Some(self.visual_strip_index_for_tab(new_index));
            cx.notify();
        }
    }

    fn drop_tab_to_end(&mut self, dragged_id: Uuid, cx: &mut Context<Self>) {
        let active_id = self.terminal_page.active_tab_id();
        if let Some(new_index) = move_item_to_end_ungrouped(
            &mut self.terminal_page.tabs,
            |tab| tab.id,
            |tab, group| tab.group_id = group,
            dragged_id,
        ) {
            self.terminal_page.prune_empty_groups();
            self.terminal_page.restore_active_by_id(active_id);
            self.terminal_page.pending_tab_reveal =
                Some(self.visual_strip_index_for_tab(new_index));
            cx.notify();
        }
    }

    fn drop_group_onto_tab(
        &mut self,
        dragged_group: Uuid,
        target_tab_id: Uuid,
        cx: &mut Context<Self>,
    ) {
        let Some(target_idx) = self
            .terminal_page
            .tabs
            .iter()
            .position(|tab| tab.id == target_tab_id)
        else {
            return;
        };
        let target_block = match self.terminal_page.tabs[target_idx].group_id {
            Some(target_group) => self.terminal_page.group_range(target_group),
            None => Some(target_idx..(target_idx + 1)),
        };
        self.drop_group_onto_block(dragged_group, target_block, cx);
    }

    fn drop_group_onto_group(
        &mut self,
        dragged_group: Uuid,
        target_group: Uuid,
        cx: &mut Context<Self>,
    ) {
        if dragged_group == target_group {
            return;
        }
        let target_block = self.terminal_page.group_range(target_group);
        self.drop_group_onto_block(dragged_group, target_block, cx);
    }

    fn drop_group_onto_block(
        &mut self,
        dragged_group: Uuid,
        target_block: Option<Range<usize>>,
        cx: &mut Context<Self>,
    ) {
        let active_id = self.terminal_page.active_tab_id();
        if move_group_block(
            &mut self.terminal_page.tabs,
            |tab| tab.group_id,
            dragged_group,
            target_block,
        )
        .is_some()
        {
            self.terminal_page.restore_active_by_id(active_id);
            cx.notify();
        }
    }

    fn toggle_terminal_group_collapsed(&mut self, group_id: Uuid, cx: &mut Context<Self>) {
        if let Some(group) = self.terminal_page.group_mut(group_id) {
            group.collapsed = !group.collapsed;
            cx.notify();
        }
    }

    fn set_terminal_group_color(
        &mut self,
        group_id: Uuid,
        color: TabGroupColor,
        cx: &mut Context<Self>,
    ) {
        if let Some(group) = self.terminal_page.group_mut(group_id) {
            group.color = color;
            cx.notify();
        }
    }

    fn ungroup_terminal_group(&mut self, group_id: Uuid, cx: &mut Context<Self>) {
        for tab in &mut self.terminal_page.tabs {
            if tab.group_id == Some(group_id) {
                tab.group_id = None;
            }
        }
        self.terminal_page.prune_empty_groups();
        cx.notify();
    }

    fn close_terminal_group(
        &mut self,
        group_id: Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let active_id = self.terminal_page.active_tab_id();
        let active_was_in_group = self
            .terminal_page
            .active_tab_ref()
            .is_some_and(|tab| tab.group_id == Some(group_id));

        let mut i = 0;
        let mut first_removed = None;
        while i < self.terminal_page.tabs.len() {
            if self.terminal_page.tabs[i].group_id == Some(group_id) {
                first_removed.get_or_insert(i);
                let removed = self.terminal_page.tabs.remove(i);
                let mut panes = Vec::new();
                removed.root.into_panes(&mut panes);
                for pane in panes {
                    self.teardown_terminal_pane(pane, window, cx);
                }
            } else {
                i += 1;
            }
        }
        self.terminal_page.prune_empty_groups();

        if self.terminal_page.tabs.is_empty() {
            self.terminal_page.active_tab = None;
            self.terminal_page.pending_tab_reveal = None;
            self.terminal_page.pending_focus = None;
            window.focus(&self.page_focus, cx);
        } else if active_was_in_group {
            let next = first_removed
                .unwrap_or(0)
                .min(self.terminal_page.tabs.len() - 1);
            if let Some(group_id) = self.terminal_page.tabs[next].group_id
                && let Some(group) = self.terminal_page.group_mut(group_id)
            {
                group.collapsed = false;
            }
            self.terminal_page.active_tab = Some(next);
            self.focus_active_terminal_page_tab(window, cx);
        } else {
            self.terminal_page.restore_active_by_id(active_id);
        }
        cx.notify();
    }

    fn begin_terminal_group_rename(
        &mut self,
        group_id: Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(name) = self
            .terminal_page
            .group(group_id)
            .map(|group| group.name.clone())
        else {
            return;
        };
        self.terminal_page.renaming_group = Some(group_id);
        self.terminal_page
            .group_rename_input
            .update(cx, |input, cx| {
                input.set_content(name, cx);
                input.select_all_text(cx);
            });
        let focus = self.terminal_page.group_rename_input.read(cx).focus();
        window.on_next_frame(move |window, cx| window.focus(&focus, cx));
        cx.notify();
    }

    pub(super) fn commit_terminal_group_rename(&mut self, cx: &mut Context<Self>) {
        let Some(group_id) = self.terminal_page.renaming_group.take() else {
            return;
        };
        let name = self
            .terminal_page
            .group_rename_input
            .read(cx)
            .content()
            .trim()
            .to_owned();
        if !name.is_empty()
            && let Some(group) = self.terminal_page.group_mut(group_id)
        {
            group.name = name;
        }
        cx.notify();
    }

    fn cancel_terminal_group_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.terminal_page.renaming_group.take().is_none() {
            return;
        }
        self.focus_active_terminal_page_tab(window, cx);
        cx.notify();
    }

    /// Compute the child index inside `#terminal-page-tabs` for `tab_index`
    /// (accounting for group pills and collapsed groups).
    fn visual_strip_index_for_tab(&self, target_index: usize) -> usize {
        let mut child_index = 0usize;
        let mut previous_group: Option<Uuid> = None;
        for (index, tab) in self.terminal_page.tabs.iter().enumerate() {
            if tab.group_id != previous_group {
                if tab.group_id.is_some() {
                    if index == target_index {
                        let collapsed = tab
                            .group_id
                            .and_then(|gid| self.terminal_page.group(gid))
                            .is_some_and(|group| group.collapsed);
                        return if collapsed {
                            child_index
                        } else {
                            child_index + 1
                        };
                    }
                    child_index += 1;
                }
                previous_group = tab.group_id;
            }
            let collapsed = tab
                .group_id
                .and_then(|gid| self.terminal_page.group(gid))
                .is_some_and(|group| group.collapsed);
            if index == target_index {
                return child_index.saturating_sub(usize::from(collapsed));
            }
            if !collapsed {
                child_index += 1;
            }
        }
        child_index
    }

    pub(super) fn focus_active_terminal_page_tab(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = self.terminal_page.active_tab_ref() {
            let focus = tab.active_pane_ref().view.read(cx).focus_handle(cx);
            self.terminal_page.pending_focus = None;
            window.focus(&focus, cx);
        } else {
            self.terminal_page.pending_focus = None;
            window.focus(&self.page_focus, cx);
        }
    }

    // ── Keyboard Actions ───────────────────────────────────────────────────

    pub(super) fn terminal_new_tab_action(
        &mut self,
        _: &TerminalNewTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_page != Some(AppPage::Terminal) {
            return;
        }
        let cwd = self.terminal_page_new_tab_cwd();
        self.open_terminal_page_tab(cwd, cx);
        self.focus_active_terminal_page_tab(window, cx);
    }

    pub(super) fn terminal_close_tab_action(
        &mut self,
        _: &TerminalCloseTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_page != Some(AppPage::Terminal) {
            return;
        }
        if let Some(active) = self.terminal_page.active_tab {
            self.close_terminal_page_tab(active, window, cx);
        }
    }

    pub(super) fn terminal_split_right_action(
        &mut self,
        _: &TerminalSplitRight,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_page != Some(AppPage::Terminal) {
            return;
        }
        self.split_active_terminal_pane(SplitAxis::Vertical, window, cx);
    }

    pub(super) fn terminal_split_down_action(
        &mut self,
        _: &TerminalSplitDown,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_page != Some(AppPage::Terminal) {
            return;
        }
        self.split_active_terminal_pane(SplitAxis::Horizontal, window, cx);
    }

    pub(super) fn terminal_toggle_pane_zoom_action(
        &mut self,
        _: &TerminalTogglePaneZoom,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_page != Some(AppPage::Terminal) {
            return;
        }
        self.toggle_active_pane_zoom(window, cx);
    }

    pub(super) fn terminal_focus_pane_left_action(
        &mut self,
        _: &TerminalFocusPaneLeft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_page == Some(AppPage::Terminal) {
            self.focus_split_pane_direction(SplitDirection::Left, window, cx);
        }
    }

    pub(super) fn terminal_focus_pane_right_action(
        &mut self,
        _: &TerminalFocusPaneRight,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_page == Some(AppPage::Terminal) {
            self.focus_split_pane_direction(SplitDirection::Right, window, cx);
        }
    }

    pub(super) fn terminal_focus_pane_up_action(
        &mut self,
        _: &TerminalFocusPaneUp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_page == Some(AppPage::Terminal) {
            self.focus_split_pane_direction(SplitDirection::Up, window, cx);
        }
    }

    pub(super) fn terminal_focus_pane_down_action(
        &mut self,
        _: &TerminalFocusPaneDown,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_page == Some(AppPage::Terminal) {
            self.focus_split_pane_direction(SplitDirection::Down, window, cx);
        }
    }

    pub(super) fn terminal_focus_prev_pane_action(
        &mut self,
        _: &TerminalFocusPrevPane,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_page == Some(AppPage::Terminal) {
            self.cycle_terminal_split_pane(-1, window, cx);
        }
    }

    pub(super) fn terminal_focus_next_pane_action(
        &mut self,
        _: &TerminalFocusNextPane,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_page == Some(AppPage::Terminal) {
            self.cycle_terminal_split_pane(1, window, cx);
        }
    }

    pub(super) fn terminal_resize_pane_left_action(
        &mut self,
        _: &TerminalResizePaneLeft,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_page == Some(AppPage::Terminal) {
            self.resize_active_split(SplitAxis::Vertical, -KEYBOARD_SPLIT_RESIZE_STEP, cx);
        }
    }

    pub(super) fn terminal_resize_pane_right_action(
        &mut self,
        _: &TerminalResizePaneRight,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_page == Some(AppPage::Terminal) {
            self.resize_active_split(SplitAxis::Vertical, KEYBOARD_SPLIT_RESIZE_STEP, cx);
        }
    }

    pub(super) fn terminal_resize_pane_up_action(
        &mut self,
        _: &TerminalResizePaneUp,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_page == Some(AppPage::Terminal) {
            self.resize_active_split(SplitAxis::Horizontal, -KEYBOARD_SPLIT_RESIZE_STEP, cx);
        }
    }

    pub(super) fn terminal_resize_pane_down_action(
        &mut self,
        _: &TerminalResizePaneDown,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_page == Some(AppPage::Terminal) {
            self.resize_active_split(SplitAxis::Horizontal, KEYBOARD_SPLIT_RESIZE_STEP, cx);
        }
    }

    pub(super) fn terminal_equalize_splits_action(
        &mut self,
        _: &TerminalEqualizeSplits,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_page == Some(AppPage::Terminal) {
            self.equalize_active_splits(cx);
        }
    }

    pub(super) fn terminal_prev_tab_action(
        &mut self,
        _: &TerminalPrevTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_page != Some(AppPage::Terminal) {
            return;
        }
        if let Some(next) = step_tab_index(
            self.terminal_page.active_tab,
            self.terminal_page.tabs.len(),
            -1,
        ) {
            self.select_terminal_page_tab(next, window, cx);
        }
    }

    pub(super) fn terminal_next_tab_action(
        &mut self,
        _: &TerminalNextTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_page != Some(AppPage::Terminal) {
            return;
        }
        if let Some(next) = step_tab_index(
            self.terminal_page.active_tab,
            self.terminal_page.tabs.len(),
            1,
        ) {
            self.select_terminal_page_tab(next, window, cx);
        }
    }

    pub(super) fn terminal_select_tab_slot(
        &mut self,
        one_based_slot: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_page != Some(AppPage::Terminal) {
            return;
        }
        if let Some(index) = resolve_tab_select_index(one_based_slot, self.terminal_page.tabs.len())
        {
            self.select_terminal_page_tab(index, window, cx);
        }
    }

    fn navigate_terminal_page_tabs(
        &mut self,
        current: usize,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.modifiers.modified() {
            return;
        }
        let len = self.terminal_page.tabs.len();
        if len == 0 {
            return;
        }
        let last = len - 1;
        let next = match event.keystroke.key.as_str() {
            "home" => 0,
            "end" => last,
            "left" => current.checked_sub(1).unwrap_or(last),
            "right" => (current + 1) % len,
            "escape" => {
                self.focus_active_terminal_page_tab(window, cx);
                cx.stop_propagation();
                return;
            }
            _ => return,
        };
        if let Some(group_id) = self.terminal_page.tabs[next].group_id
            && let Some(group) = self.terminal_page.group_mut(group_id)
        {
            group.collapsed = false;
        }
        self.terminal_page.pending_tab_reveal = Some(self.visual_strip_index_for_tab(next));
        let tab_id = self.terminal_page.tabs[next].id;
        let menu = self.menu_handle(format!("terminal-tab-menu-{tab_id}"), cx);
        window.focus(menu.trigger_focus(), cx);
        cx.stop_propagation();
        cx.notify();
    }

    // ── Titlebar & Tab Rendering ───────────────────────────────────────────

    fn render_terminal_page_new_tab_menu(&self, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        let new_tab_tooltip = format!(
            "{} ({})",
            tr!("terminal.new_tab"),
            crate::platform::primary_shortcut("⌘T", "Ctrl+T")
        );
        let add_button = icon_button("terminal-page-new-tab", "icons/plus.svg", theme)
            .track_focus(&self.transcript_control_focus("terminal-page-new-tab", cx))
            .tab_index(0)
            .tab_stop(true)
            .tooltip(new_tab_tooltip)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_activation(cx, |this, window, cx| {
                let cwd = this.terminal_page_new_tab_cwd();
                this.open_terminal_page_tab(cwd, cx);
                this.focus_active_terminal_page_tab(window, cx);
            });

        let weak = cx.entity().downgrade();
        let active_cwd = self
            .terminal_page
            .active_tab_ref()
            .map(|tab| tab.active_pane_ref().cwd.clone());
        let has_active_tab = self.terminal_page.active_tab_ref().is_some();
        let home_dir = self.home_directory.clone();
        let projects = self
            .state
            .projects
            .iter()
            .filter(|project| !project.is_projectless())
            .map(|project| (project.display_name(), project.path.clone()))
            .collect::<Vec<_>>();
        let handle = self.menu_handle("terminal-page-directory-menu", cx);
        let picker = dropdown_menu(
            icon_button("terminal-page-new-in-dir", "icons/chevron-down.svg", theme)
                .track_focus(handle.trigger_focus())
                .aria_expanded(handle.is_open())
                .tooltip(tr!("terminal.new_tab_in")),
            "terminal-page-directory-menu",
            &handle,
            MenuAlign::BelowLeft,
            move |_| {
                let mut items = Vec::new();
                if has_active_tab {
                    let split_r = weak.clone();
                    let split_d = weak.clone();
                    items.push(
                        MenuItem::new(
                            format!(
                                "{} ({})",
                                tr!("terminal.split_right"),
                                crate::platform::primary_shortcut("⌘D", "Ctrl+D")
                            ),
                            move |window, cx| {
                                let _ = split_r.update(cx, |this, cx| {
                                    this.split_active_terminal_pane(
                                        SplitAxis::Vertical,
                                        window,
                                        cx,
                                    );
                                });
                            },
                        )
                        .icon("icons/panel-right.svg"),
                    );
                    items.push(
                        MenuItem::new(
                            format!(
                                "{} ({})",
                                tr!("terminal.split_down"),
                                crate::platform::primary_shortcut("⇧⌘D", "Ctrl+Shift+D")
                            ),
                            move |window, cx| {
                                let _ = split_d.update(cx, |this, cx| {
                                    this.split_active_terminal_pane(
                                        SplitAxis::Horizontal,
                                        window,
                                        cx,
                                    );
                                });
                            },
                        )
                        .icon("icons/panel-left.svg"),
                    );
                    items.push(MenuItem::Separator);
                }
                {
                    let weak = weak.clone();
                    items.push(
                        MenuItem::new(tr!("terminal.new_group"), move |window, cx| {
                            let _ = weak.update(cx, |this, cx| {
                                this.create_new_terminal_group_with_tab(window, cx);
                            });
                        })
                        .icon("icons/layout-grid.svg"),
                    );
                }
                if home_dir.is_some() || !projects.is_empty() {
                    items.push(MenuItem::Separator);
                }
                if let Some(home) = home_dir.clone() {
                    let selected = active_cwd.as_deref() == Some(home.as_path());
                    let weak = weak.clone();
                    items.push(
                        MenuItem::new(tr!("terminal.home_directory"), move |_, cx| {
                            let _ = weak.update(cx, |this, cx| {
                                this.open_terminal_page_tab(home.clone(), cx);
                            });
                        })
                        .icon("icons/terminal.svg")
                        .selected(selected),
                    );
                }
                if !projects.is_empty() && home_dir.is_some() {
                    items.push(MenuItem::Separator);
                }
                for (name, path) in &projects {
                    let selected = active_cwd.as_deref() == Some(path.as_path());
                    let weak = weak.clone();
                    let path = path.clone();
                    items.push(
                        MenuItem::new(name.clone(), move |_, cx| {
                            let _ = weak.update(cx, |this, cx| {
                                this.open_terminal_page_tab(path.clone(), cx);
                            });
                        })
                        .icon("icons/folder.svg")
                        .selected(selected),
                    );
                }
                items
            },
        );

        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(2.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(add_button)
            .child(picker)
    }

    fn render_terminal_group_pill(
        &self,
        group: &TerminalTabGroup,
        group_start: usize,
        member_count: usize,
        contains_active: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::current(cx);
        let group_id = group.id;
        let color = group.color.hsla(theme.is_dark);
        let accent = theme.accent;
        let renaming = self.terminal_page.renaming_group == Some(group_id);
        let pill_bg = color.opacity(if theme.is_dark { 0.22 } else { 0.14 });
        let pill_bg_hover = color.opacity(if theme.is_dark { 0.30 } else { 0.21 });
        let pill_border = if contains_active && group.collapsed {
            color
        } else {
            color.opacity(if theme.is_dark { 0.45 } else { 0.35 })
        };

        if renaming {
            return div()
                .id(("terminal-group-rename", group_id.as_u128() as u64))
                .key_context(GROUP_RENAME_PARENT_CONTEXT)
                .on_action(
                    cx.listener(|this, _: &CancelTerminalGroupRename, window, cx| {
                        this.cancel_terminal_group_rename(window, cx);
                    }),
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_down_out(cx.listener(move |this, _, _, cx| {
                    if this.terminal_page.renaming_group == Some(group_id) {
                        this.commit_terminal_group_rename(cx);
                    }
                }))
                .h(px(24.0))
                .min_w(px(72.0))
                .max_w(px(140.0))
                .px(px(6.0))
                .rounded(tokens::radius::sm())
                .border_1()
                .border_color(color)
                .bg(theme.surface)
                .flex_none()
                .flex()
                .items_center()
                .gap(px(5.0))
                .child(div().size(px(7.0)).flex_none().rounded_full().bg(color))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(tokens::font::caption())
                        .text_color(theme.text)
                        .child(self.terminal_page.group_rename_input.clone()),
                )
                .into_any_element();
        }

        let group_name = SharedString::from(group.name.clone());
        let tooltip_text = if group.collapsed {
            format!("{} ({member_count})", group.name)
        } else {
            group.name.clone()
        };
        let drag_payload = DraggedTerminalGroup {
            group_id,
            source_start: group_start,
            name: group_name.clone(),
            color,
            count: member_count,
        };

        let pill = div()
            .id(("terminal-group-pill", group_id.as_u128() as u64))
            .role(gpui::Role::Button)
            .aria_label(tooltip_text.clone())
            .aria_expanded(!group.collapsed)
            .tooltip(Tooltip::text(tooltip_text))
            .h(px(24.0))
            .max_w(px(140.0))
            .px(px(7.0))
            .rounded(tokens::radius::sm())
            .border_1()
            .border_color(pill_border)
            .bg(pill_bg)
            .flex_none()
            .flex()
            .items_center()
            .gap(px(5.0))
            .cursor_pointer()
            .hover(move |style| style.bg(pill_bg_hover))
            .focus_visible(move |style| style.border_color(accent))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_drag(drag_payload, |drag, _, _, cx| {
                let name = drag.name.clone();
                let color = drag.color;
                let count = drag.count;
                cx.new(|_| DraggedGroupPreview { name, color, count })
            })
            .drag_over::<DraggedTerminalTab>(move |style, _, _, _| {
                style.border_color(accent).bg(pill_bg_hover)
            })
            .drag_over::<DraggedTerminalGroup>(move |style, dragged, _, _| {
                if dragged.group_id == group_id {
                    return style;
                }
                if dragged.source_start > group_start {
                    style.border_l_2().border_color(accent)
                } else {
                    style.border_r_2().border_color(accent)
                }
            })
            .on_drop(
                cx.listener(move |this, dragged: &DraggedTerminalTab, _, cx| {
                    this.assign_tab_to_group(dragged.tab_id, group_id, cx);
                }),
            )
            .on_drop(
                cx.listener(move |this, dragged: &DraggedTerminalGroup, _, cx| {
                    this.drop_group_onto_group(dragged.group_id, group_id, cx);
                }),
            )
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                cx.stop_propagation();
                if event.click_count() == 2 {
                    this.begin_terminal_group_rename(group_id, window, cx);
                } else {
                    this.toggle_terminal_group_collapsed(group_id, cx);
                }
            }))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                if !event.keystroke.modifiers.modified() && event.keystroke.key == "f2" {
                    this.begin_terminal_group_rename(group_id, window, cx);
                    cx.stop_propagation();
                }
            }))
            .child(div().size(px(7.0)).flex_none().rounded_full().bg(color))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(tokens::font::caption())
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .child(group_name),
            )
            .when(group.collapsed, |el| {
                el.child(
                    div()
                        .flex_none()
                        .text_size(tokens::font::caption())
                        .text_color(theme.text_secondary)
                        .child(format!("{member_count}")),
                )
                .child(icon("icons/chevron-right.svg", 10.0, theme.text_tertiary))
            });

        let menu = self.menu_handle(format!("terminal-group-menu-{group_id}"), cx);
        let launcher = cx.entity().downgrade();
        let current_color = group.color;
        let collapsed = group.collapsed;
        let group_cwd = self.terminal_page.tabs[group_start + member_count - 1]
            .active_pane_ref()
            .cwd
            .clone();

        terminal_strip_context_menu(
            pill,
            SharedString::from(format!("terminal-group-ctx-{group_id}")),
            &menu,
            move |_| {
                let new_tab_launcher = launcher.clone();
                let new_tab_cwd = group_cwd.clone();
                let rename_launcher = launcher.clone();
                let color_launcher = launcher.clone();
                let toggle_launcher = launcher.clone();
                let ungroup_launcher = launcher.clone();
                let close_launcher = launcher.clone();
                vec![
                    MenuItem::new(tr!("terminal.group_new_tab"), move |window, cx| {
                        let _ = new_tab_launcher.update(cx, |this, cx| {
                            this.open_terminal_page_tab_at(
                                new_tab_cwd.clone(),
                                Some(group_id),
                                None,
                                cx,
                            );
                            this.focus_active_terminal_page_tab(window, cx);
                        });
                    })
                    .icon("icons/plus.svg"),
                    MenuItem::new(tr!("common.rename"), move |window, cx| {
                        let _ = rename_launcher.update(cx, |this, cx| {
                            this.begin_terminal_group_rename(group_id, window, cx);
                        });
                    })
                    .icon("icons/pencil.svg"),
                    MenuItem::submenu_with_value(
                        tr!("terminal.group_color"),
                        current_color.label(),
                        move |_| {
                            TabGroupColor::ALL
                                .into_iter()
                                .map(|color_choice| {
                                    let weak = color_launcher.clone();
                                    MenuItem::new(color_choice.label(), move |_, cx| {
                                        let _ = weak.update(cx, |this, cx| {
                                            this.set_terminal_group_color(
                                                group_id,
                                                color_choice,
                                                cx,
                                            );
                                        });
                                    })
                                    .selected(color_choice == current_color)
                                })
                                .collect()
                        },
                    ),
                    MenuItem::new(
                        if collapsed {
                            tr!("terminal.group_expand")
                        } else {
                            tr!("terminal.group_collapse")
                        },
                        move |_, cx| {
                            let _ = toggle_launcher.update(cx, |this, cx| {
                                this.toggle_terminal_group_collapsed(group_id, cx);
                            });
                        },
                    ),
                    MenuItem::Separator,
                    MenuItem::new(tr!("terminal.group_ungroup"), move |_, cx| {
                        let _ = ungroup_launcher.update(cx, |this, cx| {
                            this.ungroup_terminal_group(group_id, cx);
                        });
                    }),
                    MenuItem::new(tr!("terminal.group_close_all"), move |window, cx| {
                        let _ = close_launcher.update(cx, |this, cx| {
                            this.close_terminal_group(group_id, window, cx);
                        });
                    })
                    .icon("icons/x.svg"),
                ]
            },
        )
    }

    pub(super) fn render_terminal_page_titlebar(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let theme = Theme::current(cx);
        let accent = theme.accent;
        let active_tab = self.terminal_page.active_tab;
        let tab_count = self.terminal_page.tabs.len();
        let right_window_controls = self.render_client_window_controls(
            super::window_chrome::WindowControlSide::Right,
            window,
            cx,
        );
        let leading_inset = if self.sidebar_visible {
            px((TRAFFIC_LIGHT_CLEARANCE - self.sidebar_rendered_width).max(0.0))
        } else {
            px(6.0)
        };

        let groups: HashMap<_, _> = self
            .terminal_page
            .groups
            .iter()
            .map(|group| (group.id, group))
            .collect();

        let mut tabs = div()
            .id("terminal-page-tabs")
            .role(gpui::Role::TabList)
            .aria_label(tr_cow!("right_panel.terminal"))
            .h_full()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(4.0))
            .overflow_x_scroll()
            .track_scroll(&self.terminal_page.tabs_scroll_handle);

        let mut previous_group: Option<Uuid> = None;

        for (index, tab) in self.terminal_page.tabs.iter().enumerate() {
            let group = tab.group_id.and_then(|id| groups.get(&id).copied());

            if tab.group_id != previous_group {
                if let Some(group) = group {
                    // Reordering keeps each group contiguous, so this visits
                    // each group member once across the entire strip.
                    let member_count = self.terminal_page.tabs[index..]
                        .iter()
                        .take_while(|candidate| candidate.group_id == Some(group.id))
                        .count();
                    let contains_active = active_tab
                        .and_then(|active_idx| self.terminal_page.tabs.get(active_idx))
                        .is_some_and(|active| active.group_id == Some(group.id));
                    tabs = tabs.child(self.render_terminal_group_pill(
                        group,
                        index,
                        member_count,
                        contains_active,
                        cx,
                    ));
                }
                previous_group = tab.group_id;
            }

            if group.is_some_and(|group| group.collapsed) {
                continue;
            }

            let active = active_tab == Some(index);
            let tab_id = tab.id;
            let active_pane = tab.active_pane_ref();
            let tab_cwd = active_pane.cwd.clone();
            let tab_group_id = tab.group_id;
            let pane_count = tab.pane_count();
            let is_zoomed = tab.zoomed_pane.is_some();
            let group_color = group.map(|group| group.color.hsla(theme.is_dark));
            let view = active_pane.view.read(cx);
            let label =
                SharedString::from(view.custom_title().map(str::to_owned).unwrap_or_else(|| {
                    fallback_tab_label(&tab_cwd, self.home_directory.as_deref())
                }));
            let path_display =
                super::settings::abbreviate_home_path(&tab_cwd, self.home_directory.as_deref());
            let tooltip_text = if view.custom_title().is_some() {
                format!("{label} · {path_display}")
            } else {
                path_display
            };
            let status_dot = if view.is_exited() {
                Some(theme.text_tertiary)
            } else if view.is_reconnecting() || view.is_read_only() {
                Some(theme.warning)
            } else {
                None
            };
            let close_title = if view.detaches_on_close() {
                tr!("web.terminal_detach")
            } else {
                tr!("right_panel.close_tab", title = label.clone())
            };
            let drag_payload = DraggedTerminalTab {
                tab_id,
                source_index: index,
                label: label.clone(),
                group_color,
            };

            let tab_element = div()
                .id(("terminal-page-tab", tab_id.as_u128() as u64))
                .relative()
                .role(gpui::Role::Tab)
                .aria_label(label.clone())
                .aria_selected(active)
                .tooltip(Tooltip::text(tooltip_text))
                .on_key_down(cx.listener(move |this, event, window, cx| {
                    this.navigate_terminal_page_tabs(index, event, window, cx);
                }))
                .border_1()
                .border_color(gpui::transparent_black())
                .focus_visible(move |style| style.border_color(accent))
                .h(tokens::size::control_md())
                .min_w(px(110.0))
                .max_w(px(210.0))
                .px(tokens::space::sm())
                .rounded(tokens::radius::sm())
                .flex_none()
                .flex()
                .items_center()
                .gap(px(6.0))
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_aux_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                    if event.is_middle_click() {
                        cx.stop_propagation();
                        this.close_terminal_page_tab(index, window, cx);
                    }
                }))
                .on_drag(drag_payload, |drag, _, _, cx| {
                    let label = drag.label.clone();
                    let group_color = drag.group_color;
                    cx.new(|_| DraggedTabPreview { label, group_color })
                })
                .drag_over::<DraggedTerminalTab>(move |style, dragged, _, _| {
                    if dragged.tab_id == tab_id {
                        return style;
                    }
                    if dragged.source_index > index {
                        style.border_l_2().border_color(accent)
                    } else {
                        style.border_r_2().border_color(accent)
                    }
                })
                .drag_over::<DraggedTerminalGroup>(move |style, dragged, _, _| {
                    if tab_group_id == Some(dragged.group_id) {
                        return style;
                    }
                    if dragged.source_start > index {
                        style.border_l_2().border_color(accent)
                    } else {
                        style.border_r_2().border_color(accent)
                    }
                })
                .on_drop(
                    cx.listener(move |this, dragged: &DraggedTerminalTab, _, cx| {
                        this.drop_tab_onto_tab(dragged.tab_id, tab_id, cx);
                    }),
                )
                .on_drop(
                    cx.listener(move |this, dragged: &DraggedTerminalGroup, _, cx| {
                        this.drop_group_onto_tab(dragged.group_id, tab_id, cx);
                    }),
                )
                .when(active, |element| {
                    element.bg(theme.surface).border_color(theme.border)
                })
                .when(!active, |element| {
                    element.hover(|element| element.bg(theme.overlay))
                })
                .child(icon(
                    "icons/terminal.svg",
                    tokens::size::ICON_SM,
                    if active {
                        theme.text
                    } else {
                        theme.text_secondary
                    },
                ))
                .when_some(status_dot, |element, color| {
                    element.child(div().size(px(6.0)).flex_none().rounded_full().bg(color))
                })
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .text_size(tokens::font::subhead())
                        .when(active, |el| el.font_weight(FontWeight::MEDIUM))
                        .text_color(if active {
                            theme.text
                        } else {
                            theme.text_secondary
                        })
                        .child(label),
                )
                .when(pane_count > 1, |element| {
                    element.child(
                        div()
                            .flex_none()
                            .h(px(16.0))
                            .px(px(4.0))
                            .rounded(tokens::radius::xs())
                            .bg(if is_zoomed {
                                theme.accent.opacity(0.18)
                            } else {
                                theme.overlay
                            })
                            .flex()
                            .items_center()
                            .text_size(px(10.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if is_zoomed {
                                theme.accent
                            } else {
                                theme.text_tertiary
                            })
                            .child(if is_zoomed {
                                format!("{pane_count}·Z")
                            } else {
                                format!("{pane_count}")
                            }),
                    )
                })
                .child(
                    super::right_panel::tab_close_button(
                        ("close-terminal-page-tab", tab_id.as_u128() as u64),
                        &tab.close_focus,
                        close_title,
                        theme,
                    )
                    .on_activation(cx, move |this, window, cx| {
                        this.close_terminal_page_tab(index, window, cx);
                    }),
                )
                .when_some(group_color, |element, color| {
                    element.child(
                        div()
                            .absolute()
                            .left(px(6.0))
                            .right(px(6.0))
                            .bottom_0()
                            .h(px(2.0))
                            .rounded_full()
                            .bg(color),
                    )
                })
                .on_activation(cx, move |this, window, cx| {
                    if this.terminal_page.active_tab != Some(index) {
                        this.select_terminal_page_tab(index, window, cx);
                    } else {
                        this.focus_active_terminal_page_tab(window, cx);
                    }
                });

            let tab_menu = self.menu_handle(format!("terminal-tab-menu-{tab_id}"), cx);
            let launcher = cx.entity().downgrade();

            tabs = tabs.child(terminal_strip_context_menu(
                tab_element,
                SharedString::from(format!("terminal-tab-ctx-{tab_id}")),
                &tab_menu,
                move |cx| {
                    let mut items = Vec::new();
                    {
                        let split_r = launcher.clone();
                        let split_d = launcher.clone();
                        items.push(
                            MenuItem::new(tr!("terminal.split_right"), move |window, cx| {
                                let _ = split_r.update(cx, |this, cx| {
                                    if let Some(idx) = this
                                        .terminal_page
                                        .tabs
                                        .iter()
                                        .position(|tab| tab.id == tab_id)
                                    {
                                        this.select_terminal_page_tab(idx, window, cx);
                                        this.split_active_terminal_pane(
                                            SplitAxis::Vertical,
                                            window,
                                            cx,
                                        );
                                    }
                                });
                            })
                            .icon("icons/panel-right.svg"),
                        );
                        items.push(
                            MenuItem::new(tr!("terminal.split_down"), move |window, cx| {
                                let _ = split_d.update(cx, |this, cx| {
                                    if let Some(idx) = this
                                        .terminal_page
                                        .tabs
                                        .iter()
                                        .position(|tab| tab.id == tab_id)
                                    {
                                        this.select_terminal_page_tab(idx, window, cx);
                                        this.split_active_terminal_pane(
                                            SplitAxis::Horizontal,
                                            window,
                                            cx,
                                        );
                                    }
                                });
                            })
                            .icon("icons/panel-left.svg"),
                        );
                        items.push(MenuItem::Separator);
                    }
                    {
                        let weak = launcher.clone();
                        items.push(
                            MenuItem::new(tr!("terminal.add_to_new_group"), move |window, cx| {
                                let _ = weak.update(cx, |this, cx| {
                                    this.create_group_for_tab(tab_id, window, cx);
                                });
                            })
                            .icon("icons/layout-grid.svg"),
                        );
                    }
                    // Resolve destinations only for the open menu. Building
                    // this list for every tab copied every group name per frame.
                    let groups_for_sub = launcher
                        .read_with(cx, |this, _| {
                            this.terminal_page
                                .groups
                                .iter()
                                .filter(|group| Some(group.id) != tab_group_id)
                                .map(|group| (group.id, group.name.clone()))
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    if !groups_for_sub.is_empty() {
                        let weak = launcher.clone();
                        items.push(MenuItem::submenu_with_value(
                            tr!("terminal.move_to_group"),
                            String::new(),
                            move |_| {
                                groups_for_sub
                                    .iter()
                                    .map(|(gid, gname)| {
                                        let gid = *gid;
                                        let weak = weak.clone();
                                        MenuItem::new(gname.clone(), move |_, cx| {
                                            let _ = weak.update(cx, |this, cx| {
                                                this.assign_tab_to_group(tab_id, gid, cx);
                                            });
                                        })
                                    })
                                    .collect()
                            },
                        ));
                    }
                    if tab_group_id.is_some() {
                        let weak = launcher.clone();
                        items.push(MenuItem::new(
                            tr!("terminal.remove_from_group"),
                            move |_, cx| {
                                let _ = weak.update(cx, |this, cx| {
                                    this.remove_tab_from_group(tab_id, cx);
                                });
                            },
                        ));
                    }
                    items.push(MenuItem::Separator);
                    {
                        let weak = launcher.clone();
                        let cwd = tab_cwd.clone();
                        items.push(
                            MenuItem::new(tr!("terminal.duplicate_tab"), move |window, cx| {
                                let _ = weak.update(cx, |this, cx| {
                                    let insert_at = this
                                        .terminal_page
                                        .tabs
                                        .iter()
                                        .position(|tab| tab.id == tab_id)
                                        .map(|idx| idx + 1);
                                    this.open_terminal_page_tab_at(
                                        cwd.clone(),
                                        tab_group_id,
                                        insert_at,
                                        cx,
                                    );
                                    this.focus_active_terminal_page_tab(window, cx);
                                });
                            })
                            .icon("icons/copy.svg"),
                        );
                    }
                    items.push(MenuItem::Separator);
                    {
                        let weak = launcher.clone();
                        items.push(
                            MenuItem::new(tr!("terminal.close_tab"), move |window, cx| {
                                let _ = weak.update(cx, |this, cx| {
                                    if let Some(idx) = this
                                        .terminal_page
                                        .tabs
                                        .iter()
                                        .position(|tab| tab.id == tab_id)
                                    {
                                        this.close_terminal_page_tab(idx, window, cx);
                                    }
                                });
                            })
                            .icon("icons/x.svg"),
                        );
                    }
                    if tab_count > 1 {
                        let weak = launcher.clone();
                        items.push(MenuItem::new(
                            tr!("terminal.close_other_tabs"),
                            move |window, cx| {
                                let _ = weak.update(cx, |this, cx| {
                                    this.close_other_terminal_page_tabs(tab_id, window, cx);
                                });
                            },
                        ));
                    }
                    items
                },
            ));
        }

        let tab_strip = div()
            .relative()
            .h_full()
            .min_w_0()
            .flex_shrink(1.0)
            .overflow_hidden()
            .pl(leading_inset)
            .child(tabs)
            .when_some(
                self.terminal_page.pending_tab_reveal,
                |element, item_index| {
                    element.child(terminal_tab_scroll_reveal_guard(
                        self.terminal_page.tabs_scroll_handle.clone(),
                        item_index,
                        cx.entity().downgrade(),
                    ))
                },
            );

        let trailing_drag_and_drop = self.window_drag_region(
            div()
                .id("terminal-header-center-drag-region")
                .h_full()
                .flex_1()
                .min_w(px(24.0))
                .border_l_2()
                .border_color(gpui::transparent_black())
                .drag_over::<DraggedTerminalTab>(move |style, _, _, _| style.border_color(accent))
                .drag_over::<DraggedTerminalGroup>(move |style, _, _, _| style.border_color(accent))
                .on_drop(cx.listener(|this, dragged: &DraggedTerminalTab, _, cx| {
                    this.drop_tab_to_end(dragged.tab_id, cx);
                }))
                .on_drop(cx.listener(|this, dragged: &DraggedTerminalGroup, _, cx| {
                    this.drop_group_onto_block(dragged.group_id, None, cx);
                })),
            cx,
        );

        div()
            .id("window-header")
            .h(tokens::size::titlebar_height())
            .flex_none()
            .flex()
            .items_center()
            .gap(px(4.0))
            .pr(tokens::size::window_edge_inset())
            .when(!self.sidebar_visible, |bar| {
                bar.child(self.render_titlebar_nav_cluster(window, cx))
            })
            .when(self.terminal_page.tabs.is_empty(), |bar| {
                bar.child(
                    self.window_drag_region(
                        div()
                            .id("terminal-empty-title-drag")
                            .h_full()
                            .pl(px(14.0
                                + (TRAFFIC_LIGHT_CLEARANCE - self.sidebar_rendered_width)
                                    .max(0.0)))
                            .flex()
                            .items_center()
                            .gap(px(7.0))
                            .child(
                                div()
                                    .text_size(tokens::font::body())
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .child(tr_cow!("right_panel.terminal")),
                            ),
                        cx,
                    ),
                )
            })
            .when(!self.terminal_page.tabs.is_empty(), |bar| {
                bar.child(tab_strip)
            })
            .child(self.render_terminal_page_new_tab_menu(cx))
            .child(trailing_drag_and_drop)
            .when(self.fps_counter_visible, |bar| {
                bar.child(self.render_fps_counter(cx))
            })
            .children(right_window_controls)
    }

    // ── Split Tree Surface Rendering ───────────────────────────────────────

    fn render_split_node(
        &self,
        node: &SplitNode,
        active_pane: Uuid,
        has_splits: bool,
        corners: TerminalCorners,
        #[cfg(not(launcher_ghostty))] available_width: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match node {
            SplitNode::Leaf(pane) => {
                let is_active = pane.id == active_pane;
                pane.view.update(cx, |terminal, _| {
                    terminal.set_corners(corners);
                    terminal.set_pane_focused_hint(has_splits.then_some(is_active));
                    #[cfg(not(launcher_ghostty))]
                    terminal.set_panel_width(available_width);
                });
                pane.view.clone().into_any_element()
            }
            SplitNode::Split {
                id,
                axis,
                ratio,
                bounds,
                first,
                second,
            } => {
                let theme = Theme::current(cx);
                let split_id = *id;
                let axis = *axis;
                let ratio = *ratio;
                let (c1, c2) = match axis {
                    SplitAxis::Vertical => (
                        TerminalCorners {
                            top_right: false,
                            bottom_right: false,
                            ..corners
                        },
                        TerminalCorners {
                            top_left: false,
                            bottom_left: false,
                            ..corners
                        },
                    ),
                    SplitAxis::Horizontal => (
                        TerminalCorners {
                            bottom_left: false,
                            bottom_right: false,
                            ..corners
                        },
                        TerminalCorners {
                            top_left: false,
                            top_right: false,
                            ..corners
                        },
                    ),
                };

                #[cfg(not(launcher_ghostty))]
                let (w1, w2) = match axis {
                    SplitAxis::Vertical => (
                        (available_width * ratio).max(160.0),
                        (available_width * (1.0 - ratio)).max(160.0),
                    ),
                    SplitAxis::Horizontal => (available_width, available_width),
                };

                let first_el = self.render_split_node(
                    first,
                    active_pane,
                    has_splits,
                    c1,
                    #[cfg(not(launcher_ghostty))]
                    w1,
                    cx,
                );
                let second_el = self.render_split_node(
                    second,
                    active_pane,
                    has_splits,
                    c2,
                    #[cfg(not(launcher_ghostty))]
                    w2,
                    cx,
                );

                let bounds_probe = bounds.clone();
                let drag_payload = DraggedSplitDivider {
                    split_id,
                    axis,
                    container_bounds: bounds.clone(),
                };
                let divider = match axis {
                    SplitAxis::Vertical => div()
                        .id(("terminal-split-divider", split_id.as_u128() as u64))
                        .w(px(5.0))
                        .h_full()
                        .flex_none()
                        .flex()
                        .justify_center()
                        .cursor_col_resize()
                        .bg(theme.terminal)
                        .group("terminal-split-divider")
                        .child(
                            div()
                                .w(px(1.0))
                                .h_full()
                                .bg(theme.border)
                                .group_hover("terminal-split-divider", |style| {
                                    style.w(px(2.0)).bg(theme.accent)
                                }),
                        ),
                    SplitAxis::Horizontal => div()
                        .id(("terminal-split-divider", split_id.as_u128() as u64))
                        .h(px(5.0))
                        .w_full()
                        .flex_none()
                        .flex()
                        .flex_col()
                        .justify_center()
                        .cursor_row_resize()
                        .bg(theme.terminal)
                        .group("terminal-split-divider")
                        .child(
                            div()
                                .h(px(1.0))
                                .w_full()
                                .bg(theme.border)
                                .group_hover("terminal-split-divider", |style| {
                                    style.h(px(2.0)).bg(theme.accent)
                                }),
                        ),
                }
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                    if event.click_count() == 2 {
                        this.set_split_ratio(split_id, 0.5, cx);
                        cx.stop_propagation();
                    }
                }))
                .on_drag(drag_payload, |_, _, _, cx| cx.new(|_| gpui::EmptyView));

                let container = match axis {
                    SplitAxis::Vertical => div().flex().flex_row(),
                    SplitAxis::Horizontal => div().flex().flex_col(),
                };

                container
                    .relative()
                    .size_full()
                    .min_w_0()
                    .min_h_0()
                    .child(
                        canvas(
                            move |measured, _, _| {
                                bounds_probe.set(Some(measured));
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .inset_0(),
                    )
                    .child(
                        div()
                            .flex_grow(ratio)
                            .flex_shrink(1.0)
                            .flex_basis(px(0.0))
                            .min_w_0()
                            .min_h_0()
                            .overflow_hidden()
                            .child(first_el),
                    )
                    .child(divider)
                    .child(
                        div()
                            .flex_grow(1.0 - ratio)
                            .flex_shrink(1.0)
                            .flex_basis(px(0.0))
                            .min_w_0()
                            .min_h_0()
                            .overflow_hidden()
                            .child(second_el),
                    )
                    .into_any_element()
            }
        }
    }

    pub(super) fn render_daemon_terminals(
        &self,
        cwd: PathBuf,
        in_workspace: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current(cx);
        let loading = self.terminal_page.directory_terminals.is_loading(&cwd);
        let entries = self.terminal_page.snapshot_directory_terminals(&cwd);
        let refresh_cwd = cwd.clone();

        let mut section = div()
            .w_full()
            .max_w(px(360.0))
            .mt(tokens::space::md())
            .flex()
            .flex_col()
            .items_center()
            .gap(sp(6.0))
            .text_size(tokens::font::subhead())
            .text_color(theme.text_secondary)
            .child(
                button(
                    "terminal-page-list-daemon",
                    ButtonVariant::Secondary,
                    ButtonSize::Sm,
                    loading,
                    &theme,
                )
                .track_focus(&self.transcript_control_focus("terminal-page-list-daemon", cx))
                .tab_stop(true)
                .label(if loading {
                    tr!("right_panel.terminal_loading")
                } else if entries.is_some() {
                    tr!("right_panel.terminal_refresh")
                } else if in_workspace {
                    tr!("right_panel.terminal_list")
                } else {
                    tr!("terminal.running_sessions")
                })
                .on_activation(cx, move |this, _, cx| {
                    this.refresh_terminal_page_directory(refresh_cwd.clone(), cx);
                }),
            );

        if let Some(entries) = entries {
            let items = match entries.as_ref() {
                Err(message) => {
                    return section.child(div().text_color(theme.danger).child(message.clone()));
                }
                Ok(items) => items,
            };
            if items.is_empty() {
                return section.child(tr!("right_panel.terminal_none"));
            }
            for item in items {
                let item = item.clone();
                let key = format!("terminal-page-attach-{}", item.terminal_id);
                let focus = self.transcript_control_focus(key.clone(), cx);
                let status = if item.exited {
                    tr!("terminal.process_exited")
                } else if item.has_writer {
                    tr!("right_panel.terminal_watch")
                } else {
                    tr!("right_panel.terminal_resume")
                };
                let short = item.terminal_id.simple().to_string();
                section = section.child(
                    button(
                        SharedString::from(key),
                        ButtonVariant::Ghost,
                        ButtonSize::Md,
                        false,
                        &theme,
                    )
                    .w_full()
                    .track_focus(&focus)
                    .tab_stop(true)
                    .justify_between()
                    .accessibility_label(format!(
                        "{} · {} × {} · {}",
                        &short[..8],
                        item.cols,
                        item.rows,
                        status
                    ))
                    .child(format!("{}  ·  {} × {}", &short[..8], item.cols, item.rows))
                    .child(status)
                    .on_activation(cx, move |this, _, cx| {
                        if in_workspace {
                            this.attach_workspace_terminal(&item, cx);
                        } else {
                            this.attach_terminal_page_session(&item, cx);
                        }
                    }),
                );
            }
        }
        section
    }

    fn render_terminal_page_empty_state(&self, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        use gpui_component::empty::{Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyTitle};
        let content = Empty::new()
            .p_0()
            .gap(sp(10.0))
            .max_w(px(360.0))
            .header(
                EmptyHeader::new()
                    .gap(sp(10.0))
                    .max_w(px(360.0))
                    .media(
                        EmptyMedia::new()
                            .mb_0()
                            .size(px(44.0))
                            .rounded(tokens::radius::md())
                            .bg(theme.overlay)
                            .child(icon("icons/terminal.svg", 22.0, theme.text_secondary)),
                    )
                    .title(
                        EmptyTitle::new()
                            .text_size(tokens::font::title())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child(tr_cow!("terminal.empty_title")),
                    )
                    .description(
                        EmptyDescription::new()
                            .text_size(tokens::font::subhead())
                            .line_height(tokens::font::subhead_line())
                            .text_color(theme.text_tertiary)
                            .child(tr_cow!("terminal.empty_description")),
                    ),
            )
            .child(
                button(
                    "terminal-page-empty-new",
                    ButtonVariant::Primary,
                    ButtonSize::Md,
                    false,
                    &theme,
                )
                .mt(px(4.0))
                .track_focus(&self.transcript_control_focus("terminal-page-empty-new", cx))
                .accessibility_label(tr_cow!("terminal.new_tab"))
                .tab_stop(true)
                .child(icon(
                    "icons/plus.svg",
                    tokens::size::ICON_SM,
                    theme.on_inverse,
                ))
                .child(format!(
                    "{} ({})",
                    tr!("terminal.new_tab"),
                    crate::platform::primary_shortcut("⌘T", "Ctrl+T")
                ))
                .on_activation(cx, |this, window, cx| {
                    let cwd = this.terminal_page_default_cwd();
                    this.open_terminal_page_tab(cwd, cx);
                    this.focus_active_terminal_page_tab(window, cx);
                }),
            );

        let content = content.child(self.render_daemon_terminals(
            self.terminal_page_default_cwd(),
            false,
            cx,
        ));

        div()
            .track_focus(&self.page_focus)
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .px(tokens::space::lg())
            .child(content)
    }

    pub(super) fn render_terminal_page_surface(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let theme = Theme::current(cx);
        if let Some(tab) = self.terminal_page.active_tab_ref() {
            let active_pane = tab.active_pane_ref();
            if self.terminal_page.pending_focus == Some(active_pane.id) {
                let focus = active_pane.view.read(cx).focus_handle(cx);
                window.focus(&focus, cx);
                self.terminal_page.pending_focus = None;
            }
        }

        #[cfg(not(launcher_ghostty))]
        let available_width = self.chat_viewport_width(window);

        let body = if let Some(tab) = self.terminal_page.active_tab_ref() {
            if let Some(zoomed_id) = tab.zoomed_pane
                && let Some(pane) = tab.root.pane(zoomed_id)
            {
                pane.view.update(cx, |terminal, _| {
                    terminal.set_corners(TerminalCorners::default());
                    terminal.set_pane_focused_hint(None);
                    #[cfg(not(launcher_ghostty))]
                    terminal.set_panel_width(available_width);
                });
                pane.view.clone().into_any_element()
            } else {
                let has_splits = tab.pane_count() > 1;
                self.render_split_node(
                    &tab.root,
                    tab.active_pane,
                    has_splits,
                    TerminalCorners::default(),
                    #[cfg(not(launcher_ghostty))]
                    available_width,
                    cx,
                )
            }
        } else {
            self.render_terminal_page_empty_state(cx).into_any_element()
        };

        div()
            .id("main-floating-surface")
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .bg(theme.surface)
            .rounded(tokens::radius::lg())
            .border_1()
            .border_color(theme.border)
            .overflow_hidden()
            .relative()
            .on_drag_move::<DraggedSplitDivider>(cx.listener(
                |this, event: &gpui::DragMoveEvent<DraggedSplitDivider>, _, cx| {
                    let drag = event.drag(cx);
                    let Some(bounds) = drag.container_bounds.get() else {
                        return;
                    };
                    let ratio = match drag.axis {
                        SplitAxis::Vertical => {
                            let width = f32::from(bounds.size.width);
                            if width <= 1.0 {
                                return;
                            }
                            (f32::from(event.event.position.x - bounds.origin.x)) / width
                        }
                        SplitAxis::Horizontal => {
                            let height = f32::from(bounds.size.height);
                            if height <= 1.0 {
                                return;
                            }
                            (f32::from(event.event.position.y - bounds.origin.y)) / height
                        }
                    };
                    this.set_split_ratio(drag.split_id, ratio, cx);
                },
            ))
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Debug, Eq, PartialEq)]
    struct StubTab {
        id: Uuid,
        group: Option<Uuid>,
    }

    fn stub(id: Uuid, group: Option<Uuid>) -> StubTab {
        StubTab { id, group }
    }

    #[gpui::test]
    fn terminal_strip_menu_follows_focus_after_reorder_and_builds_lazily(
        cx: &mut gpui::TestAppContext,
    ) {
        struct Strip {
            tabs: [ContextMenuHandle; 2],
            builds: Rc<Cell<usize>>,
        }
        impl Render for Strip {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().children(self.tabs.iter().enumerate().map(|(index, tab)| {
                    let builds = self.builds.clone();
                    terminal_strip_context_menu(
                        div().id(("tab", index)).w(px(100.)).h(px(24.)),
                        format!("terminal-menu-{index}").into(),
                        tab,
                        move |_| {
                            builds.set(builds.get() + 1);
                            vec![MenuItem::new("Rename", |_, _| {})]
                        },
                    )
                }))
            }
        }
        cx.update(gpui_component::init);
        let first = cx.update(ContextMenuHandle::new);
        let second = cx.update(ContextMenuHandle::new);
        let builds = Rc::new(Cell::new(0));
        let (view, cx) = cx.add_window_view(|_, _| Strip {
            tabs: [first.clone(), second.clone()],
            builds: builds.clone(),
        });
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            window.focus_next(cx);
            assert!(first.trigger_focus().is_focused(window));
        });
        view.update(cx, |strip, cx| {
            strip.tabs.swap(0, 1);
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_keystrokes("f10");
        assert!(!first.is_open() && !second.is_open());
        assert_eq!(builds.get(), 0);
        cx.simulate_keystrokes("shift-f10");
        cx.run_until_parked();
        assert!(first.is_open() && !second.is_open());
        assert!(builds.get() > 0);
    }

    #[test]
    fn closing_terminal_tab_selects_sensible_neighbor() {
        assert_eq!(active_tab_after_close(Some(0), 0, 0), None);
        assert_eq!(active_tab_after_close(Some(0), 0, 2), Some(0));
        assert_eq!(active_tab_after_close(Some(1), 1, 2), Some(1));
        assert_eq!(active_tab_after_close(Some(2), 2, 2), Some(1));
        assert_eq!(active_tab_after_close(Some(2), 0, 2), Some(1));
        assert_eq!(active_tab_after_close(Some(0), 2, 2), Some(0));
    }

    #[test]
    fn stepping_terminal_tabs_wraps_around() {
        assert_eq!(step_tab_index(None, 0, 1), None);
        assert_eq!(step_tab_index(Some(0), 3, 1), Some(1));
        assert_eq!(step_tab_index(Some(2), 3, 1), Some(0));
        assert_eq!(step_tab_index(Some(0), 3, -1), Some(2));
        assert_eq!(step_tab_index(Some(1), 3, -1), Some(0));
    }

    #[test]
    fn numeric_tab_shortcuts_map_slots_and_last_tab() {
        assert_eq!(resolve_tab_select_index(1, 0), None);
        assert_eq!(resolve_tab_select_index(1, 3), Some(0));
        assert_eq!(resolve_tab_select_index(3, 3), Some(2));
        assert_eq!(resolve_tab_select_index(4, 3), None);
        assert_eq!(resolve_tab_select_index(9, 3), Some(2));
        assert_eq!(resolve_tab_select_index(9, 12), Some(11));
    }

    #[test]
    fn fallback_tab_label_uses_tilde_for_home_and_basename_otherwise() {
        let home = Path::new("/Users/tester");
        assert_eq!(fallback_tab_label(home, Some(home)), "~");
        assert_eq!(
            fallback_tab_label(Path::new("/Users/tester/projects/launcher"), Some(home)),
            "launcher"
        );
    }

    #[test]
    fn dragging_tabs_reorders_and_inherits_target_group() {
        let (a, b, c, d) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        let g1 = Uuid::new_v4();
        let mut tabs = vec![
            stub(a, None),
            stub(b, Some(g1)),
            stub(c, Some(g1)),
            stub(d, None),
        ];

        reorder_item_to_target(&mut tabs, |t| t.id, |t| t.group, |t, g| t.group = g, d, b);
        assert_eq!(
            tabs,
            vec![
                stub(a, None),
                stub(d, Some(g1)),
                stub(b, Some(g1)),
                stub(c, Some(g1)),
            ]
        );

        reorder_item_to_target(&mut tabs, |t| t.id, |t| t.group, |t, g| t.group = g, d, a);
        assert_eq!(
            tabs,
            vec![
                stub(d, None),
                stub(a, None),
                stub(b, Some(g1)),
                stub(c, Some(g1)),
            ]
        );

        reorder_item_to_target(&mut tabs, |t| t.id, |t| t.group, |t, g| t.group = g, b, c);
        assert_eq!(
            tabs,
            vec![
                stub(d, None),
                stub(a, None),
                stub(c, Some(g1)),
                stub(b, Some(g1)),
            ]
        );
    }

    #[test]
    fn moving_into_and_detaching_from_group_preserves_contiguity() {
        let (a, b, c, d) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        let g1 = Uuid::new_v4();
        let mut tabs = vec![
            stub(a, None),
            stub(b, Some(g1)),
            stub(c, Some(g1)),
            stub(d, None),
        ];

        move_item_into_group(&mut tabs, |t| t.id, |t| t.group, |t, g| t.group = g, a, g1);
        assert_eq!(
            tabs,
            vec![
                stub(b, Some(g1)),
                stub(c, Some(g1)),
                stub(a, Some(g1)),
                stub(d, None),
            ]
        );

        detach_item_from_group(&mut tabs, |t| t.id, |t| t.group, |t, g| t.group = g, c);
        assert_eq!(
            tabs,
            vec![
                stub(b, Some(g1)),
                stub(a, Some(g1)),
                stub(c, None),
                stub(d, None),
            ]
        );
    }

    #[test]
    fn moving_group_block_keeps_all_groups_contiguous() {
        let (a, b, c, d, e) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        let g1 = Uuid::new_v4();
        let g2 = Uuid::new_v4();
        let mut tabs = vec![
            stub(a, Some(g1)),
            stub(b, Some(g1)),
            stub(c, None),
            stub(d, Some(g2)),
            stub(e, Some(g2)),
        ];

        let g2_span = group_span_in_slice(&tabs, |t| t.group, g2);
        move_group_block(&mut tabs, |t| t.group, g1, g2_span);
        assert_eq!(
            tabs,
            vec![
                stub(c, None),
                stub(d, Some(g2)),
                stub(e, Some(g2)),
                stub(a, Some(g1)),
                stub(b, Some(g1)),
            ]
        );

        move_group_block(&mut tabs, |t| t.group, g1, Some(0..1));
        assert_eq!(
            tabs,
            vec![
                stub(a, Some(g1)),
                stub(b, Some(g1)),
                stub(c, None),
                stub(d, Some(g2)),
                stub(e, Some(g2)),
            ]
        );

        move_group_block(&mut tabs, |t| t.group, g1, None);
        assert_eq!(
            tabs,
            vec![
                stub(c, None),
                stub(d, Some(g2)),
                stub(e, Some(g2)),
                stub(a, Some(g1)),
                stub(b, Some(g1)),
            ]
        );
    }

    #[test]
    fn spatial_navigation_picks_adjacent_overlapping_split_pane() {
        let (left, top_right, bottom_right) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let rects = vec![
            (
                left,
                NormalizedRect {
                    x0: 0.0,
                    y0: 0.0,
                    x1: 0.5,
                    y1: 1.0,
                },
            ),
            (
                top_right,
                NormalizedRect {
                    x0: 0.5,
                    y0: 0.0,
                    x1: 1.0,
                    y1: 0.5,
                },
            ),
            (
                bottom_right,
                NormalizedRect {
                    x0: 0.5,
                    y0: 0.5,
                    x1: 1.0,
                    y1: 1.0,
                },
            ),
        ];

        assert_eq!(
            navigate_rects(&rects, top_right, SplitDirection::Down),
            Some(bottom_right)
        );
        assert_eq!(
            navigate_rects(&rects, bottom_right, SplitDirection::Up),
            Some(top_right)
        );
        assert_eq!(
            navigate_rects(&rects, top_right, SplitDirection::Left),
            Some(left)
        );
        assert_eq!(
            navigate_rects(&rects, bottom_right, SplitDirection::Left),
            Some(left)
        );
        assert_eq!(navigate_rects(&rects, left, SplitDirection::Left), None);
        assert!(matches!(
            navigate_rects(&rects, left, SplitDirection::Right),
            Some(id) if id == top_right || id == bottom_right
        ));
    }
}
