//! Shared by the new-task greeting and the workspace pane. Both sites share
//! one background snapshot and query cache, with independent list/scroll/focus
//! slots so the card can appear in the right sidebar even on an empty task.

use super::*;
use launcher_client::git::{RepoStatus, Repository};
use launcher_client::{WorkspaceOperation, WorkspaceResult};

mod actions;
mod picker;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(super) enum CardSite {
    Greeting,
    Overview,
    Tool,
}

impl CardSite {
    pub(super) fn right_panel(
        session: Option<&AgentSession>,
        visible: bool,
        overview: bool,
    ) -> Option<Self> {
        if !visible || session.is_some_and(|session| !session.detail_loaded) {
            return None;
        }
        Some(if overview { Self::Overview } else { Self::Tool })
    }

    pub(super) fn slot_prefix(self) -> &'static str {
        match self {
            Self::Greeting => "greeting",
            Self::Overview | Self::Tool => "right-panel",
        }
    }

    fn visible_rows(self, height: f32, count: usize) -> usize {
        // Reserve space for the active tool pane when opened as a drawer.
        let (reserve, limit) = match self {
            Self::Greeting => (356.0, 4),
            Self::Overview => (444.0, 4),
            Self::Tool => (330.0, 2),
        };
        (((height - reserve) / 62.0) as usize)
            .clamp(1, limit)
            .min(count)
    }

    fn expands_inline(self) -> bool {
        matches!(self, Self::Greeting | Self::Overview)
    }
}

struct CardSlot {
    disclosure: FocusHandle,
    list: ListState,
    row_height: Pixels,
    scrollbar: Rc<ScrollbarState>,
    focus: FocusHandle,
    refresh: FocusHandle,
}

impl CardSlot {
    fn new(cx: &mut Context<Launcher>) -> Self {
        Self {
            disclosure: cx.focus_handle(),
            list: ListState::new(0, ListAlignment::Top, px(72.0)),
            row_height: px(0.0),
            scrollbar: ScrollbarState::new(),
            focus: cx.focus_handle(),
            refresh: cx.focus_handle(),
        }
    }
}

pub(super) struct RepositoryCard {
    pub(super) activity_refresh: Option<gpui::Task<()>>,
    operations: HashMap<PathBuf, actions::Operation>,
    picker: picker::RepositoryPicker,
    queries: QueryCache<PathBuf, Snapshot>,
    requests: DiscoveryRequests<PathBuf>,
    visible: Option<(PathBuf, Arc<Snapshot>)>,
    greeting: CardSlot,
    right_panel: CardSlot,
}

impl RepositoryCard {
    pub(super) fn new(cx: &mut Context<Launcher>) -> Self {
        Self {
            activity_refresh: None,
            operations: HashMap::new(),
            picker: picker::RepositoryPicker::new(cx),
            queries: QueryCache::new(MAX_CACHED_WORKSPACES),
            requests: DiscoveryRequests::new(),
            visible: None,
            greeting: CardSlot::new(cx),
            right_panel: CardSlot::new(cx),
        }
    }

    fn slot(&self, site: CardSite) -> &CardSlot {
        match site {
            CardSite::Greeting => &self.greeting,
            CardSite::Overview | CardSite::Tool => &self.right_panel,
        }
    }

    fn slot_mut(&mut self, site: CardSite) -> &mut CardSlot {
        match site {
            CardSite::Greeting => &mut self.greeting,
            CardSite::Overview | CardSite::Tool => &mut self.right_panel,
        }
    }

    fn snapshot(&self, workspace: &Path) -> Option<&Arc<Snapshot>> {
        self.visible
            .as_ref()
            .filter(|(path, _)| path == workspace)
            .map(|(_, snapshot)| snapshot)
    }

    pub(super) fn has_snapshot(&self, workspace: &Path) -> bool {
        self.snapshot(workspace).is_some()
    }

    pub(super) fn review_checkout<'a>(
        &'a self,
        workspace: &Path,
        selected: Option<&Path>,
    ) -> Option<(&'a Path, &'a str)> {
        let snapshot = self.snapshot(workspace)?;
        let row = match selected {
            Some(root) => snapshot.rows.get(snapshot.index_of(root)?)?,
            // Historical reviews are scoped to the task. A container folder
            // with no checkout of its own must never publish its first child.
            None => snapshot
                .rows
                .first()
                .filter(|row| workspace.starts_with(&row.root))?,
        };
        row.status.as_ref()?;
        Some((row.root.as_path(), row.label.as_ref()))
    }

    pub(super) fn default_root(&self, workspace: &Path) -> Option<PathBuf> {
        self.snapshot(workspace)?
            .preferred()
            .map(|row| row.root.clone())
    }

    pub(super) fn repository_missing(&self, workspace: &Path, root: &Path) -> bool {
        self.snapshot(workspace)
            .is_some_and(|snapshot| !snapshot.incomplete && snapshot.index_of(root).is_none())
    }

    pub(super) fn is_loading(&self, path: &PathBuf) -> bool {
        self.queries.is_loading(path)
    }

    pub(super) fn invalidate(&mut self, path: &PathBuf) {
        self.activity_refresh = None;
        self.queries.invalidate(path);
    }
}

#[derive(Default)]
struct Snapshot {
    rows: Vec<Row>,
    incomplete: bool,
}

struct Row {
    root: PathBuf,
    path: SharedString,
    label: SharedString,
    name: SharedString,
    depth: usize,
    continuations: u8,
    status: Option<RepoStatus>,
}

struct DisplayRow {
    row_index: usize,
    pinned: bool,
    display_name: SharedString,
    depth: usize,
    continuations: u8,
}

/// Orders pinned repositories ahead of unpinned ones while keeping tree guide
/// lines valid: pinned repositories render flat with their workspace-relative
/// label, and any unpinned child whose ancestor was pinned out promotes cleanly
/// instead of showing a dangling branch line.
fn ordered_display_rows(rows: &[Row], pinned: &[PathBuf]) -> Vec<DisplayRow> {
    let mut pinned_indices = Vec::new();
    let mut is_pinned = vec![false; rows.len()];
    for path in pinned {
        if let Some(idx) = rows.iter().position(|row| &row.root == path)
            && !is_pinned[idx]
        {
            is_pinned[idx] = true;
            pinned_indices.push(idx);
        }
    }

    if pinned_indices.is_empty() {
        return rows
            .iter()
            .enumerate()
            .map(|(row_index, row)| DisplayRow {
                row_index,
                pinned: false,
                display_name: row.name.clone(),
                depth: row.depth,
                continuations: row.continuations,
            })
            .collect();
    }

    let mut result = Vec::with_capacity(rows.len());
    for row_index in pinned_indices {
        let row = &rows[row_index];
        result.push(DisplayRow {
            row_index,
            pinned: true,
            display_name: row.label.clone(),
            depth: 0,
            continuations: 0,
        });
    }

    let unpinned_start = result.len();
    let mut ancestors = Vec::<&Path>::new();
    for (row_index, row) in rows.iter().enumerate() {
        if is_pinned[row_index] {
            continue;
        }
        while ancestors
            .last()
            .is_some_and(|parent| !row.root.starts_with(parent))
        {
            ancestors.pop();
        }
        let depth = ancestors.len();
        let display_name = if let Some(parent) = ancestors.last() {
            row.root
                .strip_prefix(parent)
                .ok()
                .filter(|relative| !relative.as_os_str().is_empty())
                .map(|relative| SharedString::from(relative.to_string_lossy().into_owned()))
                .unwrap_or_else(|| row.name.clone())
        } else if row.depth > 0 {
            row.label.clone()
        } else {
            row.name.clone()
        };
        result.push(DisplayRow {
            row_index,
            pinned: false,
            display_name,
            depth,
            continuations: 0,
        });
        ancestors.push(row.root.as_path());
    }

    let mut guides = 0u8;
    for entry in result[unpinned_start..].iter_mut().rev() {
        let depth = entry.depth.min(3);
        guides &= (1 << depth) - 1;
        entry.continuations = guides;
        if depth > 0 {
            guides |= 1 << (depth - 1);
        }
    }
    result
}

impl Snapshot {
    /// An incomplete scan can just mean an unreadable subdirectory or a
    /// time limit. It is only useful to surface once we have found a checkout.
    fn has_repositories(&self) -> bool {
        !self.rows.is_empty()
    }

    fn index_of(&self, root: &Path) -> Option<usize> {
        self.rows
            .binary_search_by(|row| row.root.as_path().cmp(root))
            .ok()
    }

    fn preferred(&self) -> Option<&Row> {
        self.rows
            .iter()
            .find(|row| row.depth == 0 || row.status.is_some())
            .or_else(|| self.rows.first())
    }

    fn load(workspace: launcher_client::WorkspaceClient, cwd: PathBuf) -> Self {
        match workspace.request(WorkspaceOperation::InspectBranches {
            cwd: cwd.clone(),
            recursive: Some(true),
        }) {
            Ok(WorkspaceResult::Repositories {
                entries,
                incomplete,
            }) => Self {
                rows: tree_rows(&cwd, entries),
                incomplete,
            },
            // A daemon predating recursive branch inspection still serves
            // the regular picker. Leave the optional overview out in that case.
            Ok(WorkspaceResult::Branches { snapshot }) => Self {
                rows: vec![],
                incomplete: snapshot.is_some(),
            },
            _ => Self {
                rows: vec![],
                incomplete: true,
            },
        }
    }
}

/// Parent-first path order lets us compact intermediate folders into a
/// relative path, while preserving separate rows for actual nested checkouts.
fn tree_rows(cwd: &Path, entries: Vec<Repository>) -> Vec<Row> {
    let folder_root = entries
        .first()
        .is_some_and(|repo| !cwd.starts_with(&repo.root));
    let mut ancestors = Vec::<PathBuf>::new();
    let mut rows = Vec::with_capacity(entries.len());
    for Repository { root, status } in entries {
        while ancestors
            .last()
            .is_some_and(|parent| !root.starts_with(parent))
        {
            ancestors.pop();
        }
        let parent = ancestors.last().map_or(cwd, PathBuf::as_path);
        let name = root
            .strip_prefix(parent)
            .ok()
            .filter(|relative| !relative.as_os_str().is_empty())
            .map(Path::as_os_str)
            .or_else(|| root.file_name())
            .unwrap_or(root.as_os_str());
        let label = root
            .strip_prefix(cwd)
            .ok()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::as_os_str)
            .unwrap_or(name);
        rows.push(Row {
            root: root.clone(),
            label: label.to_string_lossy().into_owned().into(),
            path: root.to_string_lossy().into_owned().into(),
            name: name.to_string_lossy().into_owned().into(),
            depth: ancestors.len() + usize::from(folder_root),
            continuations: 0,
            status,
        });
        ancestors.push(root);
    }
    // The visible guides show which ancestors still have following
    // siblings. Three levels leave room for names even in a narrow panel.
    let mut guides = 0;
    for row in rows.iter_mut().rev() {
        let depth = row.depth.min(3);
        guides &= (1 << depth) - 1;
        row.continuations = guides;
        if depth > 0 {
            guides |= 1 << (depth - 1);
        }
    }
    rows
}

impl Launcher {
    pub(super) fn toggle_pinned_repository(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        if let Some(index) = self
            .state
            .pinned_repositories
            .iter()
            .position(|path| path == &root)
        {
            self.state.pinned_repositories.remove(index);
        } else {
            self.state.pinned_repositories.push(root);
        }
        self.save();
        cx.notify();
    }

    /// Review can target an explicitly discovered child repository even when
    /// the task folder has no branch or worktree of its own.
    pub(super) fn can_review_workspace(&self) -> bool {
        self.workspace_has_checkout()
            || self
                .selected_workspace_path()
                .and_then(|path| self.repository_card.snapshot(path))
                .is_some_and(|snapshot| snapshot.has_repositories())
    }

    /// Revealing details after using a terminal should pick up changes that
    /// didn't produce an agent activity. Don't restart an in-flight scan.
    pub(super) fn refresh_revealed_repositories(&mut self) {
        if let Some(path) = self.selected_workspace_path().map(Path::to_owned)
            && !self.repository_card.is_loading(&path)
        {
            self.branch_snapshots.invalidate(&path);
            self.repository_card.invalidate(&path);
        }
    }

    fn show_repository_snapshot(&mut self, path: &Path, snapshot: Arc<Snapshot>) {
        let card = &mut self.repository_card;
        match card.snapshot(path) {
            Some(current) if Arc::ptr_eq(current, &snapshot) => return,
            None => {
                card.greeting.list.scroll_to(ListOffset::default());
                card.right_panel.list.scroll_to(ListOffset::default());
            }
            _ => {}
        }
        card.visible = Some((path.to_owned(), snapshot));
    }

    /// Review and the card share a single in-flight discovery per workspace.
    pub(super) fn request_repository_snapshot(
        &mut self,
        path: &PathBuf,
        cx: &mut Context<Self>,
    ) -> bool {
        let card = &mut self.repository_card;
        let query = card.requests.read(&mut card.queries, path);
        let refreshing = !matches!(query, Query::Ready(_));
        match query {
            Query::Missing(token) => {
                let daemon = self.daemon.clone();
                let path = path.clone();
                let cwd = path.clone();
                cx.spawn(async move |launcher, cx| {
                    let snapshot = cx
                        .background_executor()
                        .spawn(async move {
                            let workspace = launcher_client::WorkspaceClient::new(daemon.client());
                            Snapshot::load(workspace, cwd)
                        })
                        .await;
                    let _ = launcher.update(cx, |this, cx| {
                        let deferred = this.repository_card.requests.finish(&token);
                        if this.repository_card.queries.fulfill(token, snapshot)
                            && this
                                .selected_workspace_path()
                                .or_else(|| this.selected_project().map(|p| p.path.as_path()))
                                == Some(path.as_path())
                        {
                            if let Some(result) = this.repository_card.queries.peek(&path) {
                                let empty = !result.incomplete && !result.has_repositories();
                                this.show_repository_snapshot(&path, result);
                                this.review_repositories_ready(&path, empty, cx);
                            }
                            cx.notify();
                        }
                        // Review can be waiting for a repository without a
                        // card on screen, so a redraw alone cannot retry it.
                        if let Some(next) = deferred
                            && this
                                .selected_workspace_path()
                                .or_else(|| this.selected_project().map(|p| p.path.as_path()))
                                == Some(next.as_path())
                        {
                            this.request_repository_snapshot(&next, cx);
                        }
                    });
                })
                .detach();
            }
            Query::Ready(snapshot) => self.show_repository_snapshot(path, snapshot),
            Query::Pending => {}
        }
        refreshing
    }

    pub(super) fn render_repository_card(
        &mut self,
        site: CardSite,
        width: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let project = self.selected_project().filter(|p| !p.is_projectless())?;
        let path = self
            .selected_workspace_path()
            .unwrap_or(&project.path)
            .to_owned();
        let refreshing = self.request_repository_snapshot(&path, cx);
        // Keep the previous results while refreshing, but never reuse another
        // workspace's tree (including when switching to a projectless draft).
        let card = &self.repository_card;
        let snapshot = card.snapshot(&path)?.clone();
        if !snapshot.has_repositories() {
            return None;
        }
        let count = snapshot.rows.len();

        let theme = Theme::current(cx);
        let rem = window.rem_size();
        let compact = px(width) < sp(394.0).to_pixels(rem);
        let tool = site == CardSite::Tool;
        let collapsed = tool && !self.right_panel_repositories_expanded;
        let single = count == 1
            && !snapshot.incomplete
            && snapshot.rows[0].path.as_ref() == path.to_string_lossy().as_ref()
            && snapshot.rows[0].status.is_some();
        let slot = self.repository_card.slot(site);
        let prefix = site.slot_prefix();
        let refresh_path = path.clone();
        let refresh = icon_button(
            SharedString::from(format!("{prefix}-refresh-repositories")),
            "icons/rotate-cw.svg",
            theme,
        )
        .track_focus(&slot.refresh)
        .tab_index(0)
        .tab_stop(true)
        .flex_none()
        .tooltip(Tooltip::text(tr!("repositories.refresh")))
        .when(refreshing, |el| el.opacity(0.45))
        .on_activation(cx, move |this, _, cx| {
            if !refreshing {
                // The title bar and footer share a separate branch query.
                this.branch_snapshots.invalidate(&refresh_path);
                this.repository_card.invalidate(&refresh_path);
                cx.notify();
            }
        });
        let heading = div()
            .id(SharedString::from(format!("{prefix}-repository-heading")))
            .flex()
            .items_center()
            .flex_none()
            .w_full()
            .h(sp(36.0))
            .pl(if tool {
                px(6.0)
            } else {
                sp(14.0).to_pixels(rem)
            })
            .pr(px(6.0))
            .gap(sp(6.0))
            .bg(theme.overlay)
            .rounded_t(px(tokens::radius::concentric(
                if tool {
                    tokens::radius::LG
                } else {
                    tokens::radius::MD
                },
                1.0,
            )))
            .border_b_1()
            .border_color(theme.border)
            .when(tool, |heading| {
                let glyph = if collapsed {
                    "icons/chevron-right.svg"
                } else {
                    "icons/chevron-down.svg"
                };
                let label = if collapsed {
                    tr!("right_panel.show_repositories")
                } else {
                    tr!("right_panel.hide_repositories")
                };
                heading
                    .track_focus(&slot.disclosure)
                    .tab_index(0)
                    .tab_stop(true)
                    .cursor_pointer()
                    .hover(|el| el.bg(theme.overlay_strong))
                    .focus_visible(|el| el.border_color(theme.accent).bg(theme.overlay_strong))
                    .child(
                        div()
                            .id(SharedString::from(format!("{prefix}-repository-disclosure")))
                            .flex_none()
                            .size(tokens::size::control_sm())
                            .flex()
                            .items_center()
                            .justify_center()
                            .tooltip(Tooltip::text(label))
                            .child(icon(glyph, tokens::size::ICON_SM, theme.text_secondary)),
                    )
                    // The refresh control handles its own activation and stops
                    // propagation. The rest of the strip is one large target.
                    .on_activation(cx, |this, _, cx| {
                        this.right_panel_repositories_expanded =
                            !this.right_panel_repositories_expanded;
                        if this.right_panel_repositories_expanded {
                            this.refresh_revealed_repositories();
                        }
                        cx.notify();
                    })
            });
        let mut container = div()
            .w_full()
            .when(site == CardSite::Greeting, |el| {
                el.mt(sp(20.0)).max_w(px(CONTENT_MAX_WIDTH))
            })
            .when(site != CardSite::Greeting, |el| el.flex_none())
            .flex()
            .flex_col()
            .min_h_0()
            .when(tool, |el| {
                el.rounded_t(px(tokens::radius::concentric(tokens::radius::LG, 1.0)))
            })
            .when(!tool, |el| {
                el.rounded(tokens::radius::md())
                    .border_1()
                    .border_color(theme.border_strong)
            })
            .when(tool && !collapsed, |el| {
                el.border_b_1().border_color(theme.border)
            })
            .bg(theme.surface)
            .text_size(tokens::font::subhead())
            .line_height(tokens::font::subhead_line())
            .text_color(theme.text_secondary);

        if single {
            let row = &snapshot.rows[0];
            let status = row.status.as_ref().unwrap();
            let controls = self.repository_controls(site, row, status, 0, compact, theme, cx);
            container = container
                .child(
                    heading
                        .child(branch_label(prefix, 0, status, !compact, theme))
                        .child(controls.remote)
                        .child(refresh),
                )
                .when(!collapsed, |el| {
                    el.child(div().px(sp(14.0)).py(sp(11.0)).child(metrics(
                        prefix,
                        0,
                        status,
                        compact,
                        0.0,
                        controls.reviews,
                        theme,
                    )))
                });
        } else {
            container = container.child(
                heading
                    .child(icon(
                        "icons/git-commit-horizontal.svg",
                        15.0,
                        theme.text_secondary,
                    ))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(tr_cow!("repositories.title")),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .min_w(sp(18.0))
                            .h(sp(18.0))
                            .px(sp(5.0))
                            .bg(theme.overlay_strong)
                            .text_color(theme.text_secondary)
                            .text_size(tokens::font::caption())
                            .child(count.to_string()),
                    )
                    .child(div().flex_1())
                    .when(collapsed && !snapshot.incomplete, |el| {
                        let root = self
                            .active_review_repository()
                            .and_then(|path| snapshot.index_of(path))
                            .and_then(|i| snapshot.rows.get(i))
                            .or_else(|| snapshot.rows.first().filter(|row| row.depth == 0));
                        el.when_some(root.and_then(|row| row.status.as_ref()), |el, status| {
                            el.child(icon("icons/git-branch.svg", 13.0, theme.text_tertiary))
                                .child(div().min_w_0().truncate().child(status.branch.clone()))
                        })
                    })
                    .when(snapshot.incomplete, |el| {
                        el.child(
                            div()
                                .truncate()
                                .text_color(theme.warning)
                                .child(tr_cow!("repositories.partial")),
                        )
                    })
                    .child(refresh),
            );
            if !collapsed {
                let display_rows =
                    Arc::new(ordered_display_rows(&snapshot.rows, &self.state.pinned_repositories));
                let pinned_count = display_rows.iter().filter(|entry| entry.pinned).count();
                let row_height = sp(62.0).to_pixels(rem).ceil();
                let build_pin = |this: &Self,
                                 row: &Row,
                                 pinned: bool,
                                 display_index: usize,
                                 cx: &mut Context<Self>| {
                    let root = row.root.clone();
                    let focus = this.transcript_control_focus(
                        format!("{prefix}-repository-pin-{display_index}"),
                        cx,
                    );
                    let tip = if pinned {
                        tr!("repositories.unpin")
                    } else {
                        tr!("repositories.pin")
                    };
                    let glyph_color = if pinned {
                        theme.favorite
                    } else {
                        theme.text_ghost
                    };
                    div()
                        .id(SharedString::from(format!(
                            "{prefix}-repository-pin-{display_index}"
                        )))
                        .track_focus(&focus)
                        .tab_index(0)
                        .tab_stop(true)
                        .flex_none()
                        .size(sp(23.0))
                        .rounded(tokens::radius::sm())
                        .border_1()
                        .border_color(gpui::transparent_black())
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .when(pinned, |el| el.bg(theme.overlay))
                        .hover(|style| style.bg(theme.overlay_strong))
                        .active(|style| style.bg(theme.overlay_strong))
                        .focus_visible(|style| style.border_color(theme.accent))
                        .tooltip(Tooltip::text(tip))
                        .child(icon("icons/pin.svg", 13.0, glyph_color))
                        .on_activation(cx, move |this, _, cx| {
                            this.toggle_pinned_repository(root.clone(), cx);
                        })
                };

                if site.expands_inline() {
                    let mut rows = div()
                        .id(SharedString::from(format!("{prefix}-repository-tree")))
                        .w_full()
                        .flex()
                        .flex_col();
                    for (display_index, entry) in display_rows.iter().enumerate() {
                        let row = &snapshot.rows[entry.row_index];
                        let controls = row.status.as_ref().map(|status| {
                            self.repository_controls(
                                site,
                                row,
                                status,
                                display_index,
                                compact,
                                theme,
                                cx,
                            )
                        });
                        let pin = (count > 1)
                            .then(|| build_pin(self, row, entry.pinned, display_index, cx));
                        let group_break = pinned_count > 0 && display_index == pinned_count;
                        rows = rows.child(repository_row(
                            prefix,
                            row,
                            entry,
                            display_index,
                            row_height,
                            compact,
                            group_break,
                            controls,
                            pin,
                            theme,
                        ));
                    }
                    container = container.child(rows);
                } else {
                    let slot = self.repository_card.slot_mut(site);
                    if slot.list.item_count() != count || slot.row_height != row_height {
                        slot.list.reset_with_uniform_height(count, row_height);
                        slot.row_height = row_height;
                    }
                    let visible = site.visible_rows(
                        f32::from(window.viewport_size().height) / f32::from(sp(1.0).to_pixels(rem)),
                        count,
                    );
                    let list_state = slot.list.clone();
                    let slot_focus = slot.focus.clone();
                    let slot_scrollbar = slot.scrollbar.clone();
                    let data = snapshot.clone();
                    let ordered = Arc::clone(&display_rows);
                    let launcher = cx.entity().downgrade();
                    let height = row_height * visible as f32;
                    let rows = div()
                        .id(SharedString::from(format!("{prefix}-repository-tree")))
                        .relative()
                        .w_full()
                        .min_h_0()
                        .h(height)
                        .rounded_b(tokens::radius::md())
                        .when(count > 1, |el| {
                            el.track_focus(&slot_focus)
                                .tab_index(0)
                                .tab_stop(true)
                                .focus_visible(|style| style.bg(theme.overlay))
                                .on_key_down(cx.listener(
                                    move |this, event: &KeyDownEvent, window, cx| {
                                        let list = &this.repository_card.slot(site).list;
                                        if event.keystroke.modifiers.modified() {
                                            return;
                                        }
                                        match event.keystroke.key.as_str() {
                                            "up" => list.scroll_by(-row_height),
                                            "down" => list.scroll_by(row_height),
                                            "pageup" => list.scroll_by(-height),
                                            "pagedown" => list.scroll_by(height),
                                            "home" => list.scroll_to(ListOffset::default()),
                                            "end" => list.scroll_to_end(),
                                            "escape" => window.focus(&this.composer_focus(cx), cx),
                                            _ => return,
                                        }
                                        cx.stop_propagation();
                                        cx.notify();
                                    },
                                ))
                        })
                        .child(
                            list(list_state.clone(), move |display_index, _, cx| {
                                let Some(entry) = ordered.get(display_index) else {
                                    return div().into_any_element();
                                };
                                let Some(row) = data.rows.get(entry.row_index) else {
                                    return div().into_any_element();
                                };
                                let (controls, pin) = launcher
                                    .update(cx, |this, cx| {
                                        let controls = row.status.as_ref().map(|status| {
                                            this.repository_controls(
                                                site,
                                                row,
                                                status,
                                                display_index,
                                                compact,
                                                theme,
                                                cx,
                                            )
                                        });
                                        let pin = (count > 1).then(|| {
                                            let root = row.root.clone();
                                            let focus = this.transcript_control_focus(
                                                format!("{prefix}-repository-pin-{display_index}"),
                                                cx,
                                            );
                                            let tip = if entry.pinned {
                                                tr!("repositories.unpin")
                                            } else {
                                                tr!("repositories.pin")
                                            };
                                            let glyph_color = if entry.pinned {
                                                theme.favorite
                                            } else {
                                                theme.text_ghost
                                            };
                                            div()
                                                .id(SharedString::from(format!(
                                                    "{prefix}-repository-pin-{display_index}"
                                                )))
                                                .track_focus(&focus)
                                                .tab_index(0)
                                                .tab_stop(true)
                                                .flex_none()
                                                .size(sp(23.0))
                                                .rounded(tokens::radius::sm())
                                                .border_1()
                                                .border_color(gpui::transparent_black())
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .cursor_pointer()
                                                .when(entry.pinned, |el| el.bg(theme.overlay))
                                                .hover(|style| style.bg(theme.overlay_strong))
                                                .active(|style| style.bg(theme.overlay_strong))
                                                .focus_visible(|style| {
                                                    style.border_color(theme.accent)
                                                })
                                                .tooltip(Tooltip::text(tip))
                                                .child(icon("icons/pin.svg", 13.0, glyph_color))
                                                .on_activation(cx, move |this, _, cx| {
                                                    this.toggle_pinned_repository(
                                                        root.clone(),
                                                        cx,
                                                    );
                                                })
                                        });
                                        (controls, pin)
                                    })
                                    .unwrap_or((None, None));
                                let group_break = pinned_count > 0 && display_index == pinned_count;
                                repository_row(
                                    prefix,
                                    row,
                                    entry,
                                    display_index,
                                    row_height,
                                    compact,
                                    group_break,
                                    controls,
                                    pin,
                                    theme,
                                )
                            })
                            .size_full(),
                        )
                        .when(count > 1, |el| {
                            el.child(scrollbar::edge_fade(
                                list_state.clone(),
                                scrollbar::FadeEdge::Bottom,
                                theme.surface,
                            ))
                            .child(scrollbar::vertical(&list_state, &slot_scrollbar))
                        });
                    container = container.child(rows);
                }
            }
        }
        Some(container.into_any_element())
    }
}

fn branch_label(
    prefix: &'static str,
    index: usize,
    status: &RepoStatus,
    show_upstream: bool,
    theme: Theme,
) -> Stateful<Div> {
    let label = match &status.upstream {
        Some(upstream) => format!("{} → {upstream}", status.branch),
        None => status.branch.clone(),
    };
    div()
        .id(SharedString::from(format!("{prefix}-repository-branch-{index}")))
        .tooltip(Tooltip::text(label))
        .flex()
        .flex_1()
        .min_w_0()
        .items_center()
        .gap(sp(5.0))
        .child(icon("icons/git-branch.svg", 14.0, theme.text_tertiary))
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_color(theme.text)
                .font_weight(FontWeight::MEDIUM)
                .child(status.branch.clone()),
        )
        .when_some(
            status.upstream.as_ref().filter(|_| show_upstream),
            |el, upstream| {
                el.child(icon("icons/arrow-right.svg", 12.0, theme.text_ghost))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(theme.text_tertiary)
                            .child(upstream.clone()),
                    )
            },
        )
}

#[allow(clippy::too_many_arguments)]
fn repository_row(
    prefix: &'static str,
    row: &Row,
    entry: &DisplayRow,
    index: usize,
    height: Pixels,
    compact: bool,
    group_break: bool,
    controls: Option<actions::RowControls>,
    pin: Option<Stateful<Div>>,
    theme: Theme,
) -> AnyElement {
    let step = if compact { 9.0 } else { 14.0 };
    let depth = entry.depth.min(3);
    let indent = step * depth as f32;
    let mut body = div()
        .id(SharedString::from(format!("{prefix}-repository-{index}")))
        .relative()
        .flex()
        .flex_col()
        .justify_center()
        .w_full()
        .h(height)
        .px(sp(14.0))
        .gap(sp(3.0))
        .when(index > 0, |el| {
            el.child(
                div()
                    .absolute()
                    .top_0()
                    .left(if group_break {
                        sp(0.0)
                    } else {
                        sp(14.0 + indent)
                    })
                    .right(if group_break { sp(0.0) } else { sp(14.0) })
                    .h(px(1.0))
                    .bg(if group_break {
                        theme.border_strong
                    } else {
                        theme.border
                    }),
            )
        });

    for level in 0..depth {
        let x = sp(15.0 + step * level as f32);
        if entry.continuations & (1 << level) != 0 {
            body = body.child(
                div()
                    .absolute()
                    .left(x)
                    .top_0()
                    .bottom_0()
                    .w(px(1.0))
                    .bg(theme.border_strong),
            );
        }
        if level + 1 == depth {
            body = body.child(
                div()
                    .absolute()
                    .top_0()
                    .left(x)
                    .h(sp(20.0))
                    .w(sp(step - 4.0))
                    .border_l_1()
                    .border_b_1()
                    .rounded_bl(tokens::radius::xs())
                    .border_color(theme.border_strong),
            );
        }
    }
    let name = div()
        .id(SharedString::from(format!("{prefix}-repository-name-{index}")))
        .flex()
        .items_center()
        .gap(sp(6.0))
        .min_w_0()
        .w(gpui::relative(if compact { 0.40 } else { 0.37 }))
        .pl(sp(indent))
        .text_color(theme.text)
        .font_weight(FontWeight::SEMIBOLD)
        .tooltip(Tooltip::text(row.path.clone()))
        .child(icon("icons/folder.svg", 14.0, theme.text_tertiary))
        .child(div().min_w_0().truncate().child(entry.display_name.clone()));
    let line = div()
        .flex()
        .w_full()
        .items_center()
        .gap(sp(if compact { 3.0 } else { 6.0 }))
        .child(name);
    if let (Some(status), Some(controls)) = (&row.status, controls) {
        body = body
            .child(
                line.child(branch_label(prefix, index, status, !compact, theme).justify_end())
                    .child(controls.remote)
                    .children(pin),
            )
            .child(metrics(
                prefix,
                index,
                status,
                compact,
                indent,
                controls.reviews,
                theme,
            ));
    } else {
        body = body
            .child(line.child(div().flex_1()).children(pin))
            .child(
                div()
                    .text_color(theme.warning)
                    .child(tr_cow!("repositories.failed")),
            );
    }
    body.into_any_element()
}

/// The left group is measured in commits; the right group is measured in
/// files. The latter deliberately counts partial staging in both columns.
fn metrics(
    prefix: &'static str,
    index: usize,
    status: &RepoStatus,
    compact: bool,
    indent: f32,
    reviews: Div,
    theme: Theme,
) -> Div {
    let metric = |glyph: &'static str, label: SharedString, value: usize, ink: Hsla| {
        let color = if value == 0 { theme.text_tertiary } else { ink };
        div()
            .flex()
            .min_w_0()
            .items_center()
            .gap(sp(4.0))
            .when(!glyph.is_empty(), |el| el.child(icon(glyph, 13.0, color)))
            .when(!label.is_empty(), |el| {
                el.child(div().truncate().min_w_0().child(label))
            })
            .child(
                div()
                    .flex_none()
                    .text_color(color)
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(value.to_string()),
            )
    };
    // Keep the divider and file counts in the same columns at every depth.
    let gutter = sp(if compact { 7.0 } else { 17.0 });
    let mut commits = div()
        .id(SharedString::from(format!("{prefix}-upstream-commits-{index}")))
        .min_w_0()
        .w(gpui::relative(if compact { 0.37 } else { 0.46 }))
        .pl(sp(indent))
        .pr(gutter)
        .flex()
        .items_center()
        .justify_between()
        .gap(sp(4.0));
    if let (Some(upstream), Some((ahead, behind))) = (&status.upstream, status.divergence) {
        commits = commits
            .tooltip(Tooltip::text(tr!(
                "repositories.comparison",
                upstream = upstream,
                ahead = ahead,
                behind = behind
            )))
            .child(metric(
                "icons/arrow-up.svg",
                if compact {
                    "".into()
                } else {
                    tr!("repositories.ahead").into()
                },
                ahead,
                theme.success,
            ))
            .child(metric(
                "icons/arrow-down.svg",
                if compact {
                    "".into()
                } else {
                    tr!("repositories.behind").into()
                },
                behind,
                theme.warning,
            ));
    } else {
        let label = if status.upstream.is_some() {
            tr_cow!("repositories.no_comparison")
        } else {
            tr_cow!("repositories.no_upstream")
        };
        commits = commits.child(
            div()
                .min_w_0()
                .truncate()
                .text_color(theme.text_tertiary)
                .child(label),
        );
    }

    div()
        .w_full()
        .flex()
        .items_center()
        .text_color(theme.text_tertiary)
        .text_size(tokens::font::subhead())
        .line_height(tokens::font::subhead_line())
        .child(commits)
        .child(
            div()
                .w(px(1.0))
                .h(sp(12.0))
                .flex_none()
                .bg(theme.border_strong),
        )
        .child(reviews.pl(gutter))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn right_panel_card_shows_for_visible_panel_including_empty_sessions() {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        assert_eq!(
            CardSite::right_panel(None, true, true),
            Some(CardSite::Overview)
        );
        assert_eq!(CardSite::right_panel(None, false, true), None);
        assert_eq!(
            CardSite::right_panel(Some(&session), true, true),
            Some(CardSite::Overview)
        );
        assert_eq!(
            CardSite::right_panel(Some(&session), true, false),
            Some(CardSite::Tool)
        );
        session.begin_turn("check the branch");
        assert_eq!(CardSite::right_panel(Some(&session), false, true), None);
        assert_eq!(
            CardSite::right_panel(Some(&session), true, true),
            Some(CardSite::Overview)
        );
        assert_eq!(
            CardSite::right_panel(Some(&session), true, false),
            Some(CardSite::Tool)
        );
        session.detail_loaded = false;
        assert_eq!(CardSite::right_panel(Some(&session), true, true), None);
    }

    #[test]
    fn repository_list_keeps_room_for_tools_and_small_windows() {
        assert_eq!(CardSite::Greeting.visible_rows(900.0, 0), 0);
        assert_eq!(CardSite::Overview.visible_rows(400.0, 12), 1);
        assert_eq!(CardSite::Overview.visible_rows(900.0, 12), 4);
        assert_eq!(CardSite::Tool.visible_rows(900.0, 12), 2);
        assert_eq!(CardSite::Tool.visible_rows(900.0, 1), 1);
    }

    fn rows(root: &str, paths: &[&str]) -> Vec<Row> {
        tree_rows(
            Path::new(root),
            paths
                .iter()
                .map(|path| Repository {
                    root: PathBuf::from(path),
                    status: None,
                })
                .collect(),
        )
    }

    #[test]
    fn empty_discovery_never_shows_git_controls_even_if_the_scan_was_partial() {
        for incomplete in [false, true] {
            let mut snapshot = Snapshot {
                rows: Vec::new(),
                incomplete,
            };
            assert!(!snapshot.has_repositories());
            snapshot.rows = rows("work", &["work/client"]);
            assert!(snapshot.has_repositories());
        }
    }

    #[test]
    fn review_choices_preserve_distinct_relative_paths_and_pick_a_default() {
        let snapshot = Snapshot {
            rows: rows(
                "work",
                &["work/apps/ui", "work/apps/ui/shared", "work/tools/ui"],
            ),
            incomplete: false,
        };
        assert_eq!(
            snapshot.preferred().unwrap().root,
            Path::new("work/apps/ui")
        );
        assert_eq!(snapshot.index_of(Path::new("work/tools/ui")), Some(2));
        assert_eq!(snapshot.index_of(Path::new("work/ui")), None);
        assert_eq!(snapshot.rows[1].label.as_ref(), "apps/ui/shared");
        assert_eq!(snapshot.rows[2].label.as_ref(), "tools/ui");
    }

    #[test]
    fn paths_stay_distinct_and_follow_only_their_own_ancestors() {
        let tree = rows(
            "app",
            &[
                "app",
                "app/api",
                "app/api/vendor/core",
                "app/api-v2",
                "app/frontend/core",
            ],
        );
        assert_eq!(
            tree.iter()
                .map(|row| row.name.as_ref())
                .collect::<Vec<&str>>(),
            ["app", "api", "vendor/core", "api-v2", "frontend/core"]
        );
        assert_eq!(
            tree.iter().map(|row| row.depth).collect::<Vec<_>>(),
            [0, 1, 2, 1, 1]
        );
        assert_eq!(
            tree.iter().map(|row| row.continuations).collect::<Vec<_>>(),
            [0, 1, 1, 1, 0]
        );
    }

    #[test]
    fn pinned_repositories_move_to_top_without_dangling_tree_guides() {
        let tree = rows(
            "app",
            &[
                "app",
                "app/api",
                "app/api/vendor/core",
                "app/frontend/core",
            ],
        );
        let ordered = ordered_display_rows(
            &tree,
            &[PathBuf::from("app/frontend/core"), PathBuf::from("app/api")],
        );
        assert_eq!(
            ordered
                .iter()
                .map(|r| (r.pinned, r.display_name.as_ref(), r.depth, r.continuations))
                .collect::<Vec<_>>(),
            vec![
                (true, "frontend/core", 0, 0),
                (true, "api", 0, 0),
                (false, "app", 0, 0),
                (false, "api/vendor/core", 1, 0),
            ]
        );
        assert!(CardSite::Greeting.expands_inline());
        assert!(CardSite::Overview.expands_inline());
        assert!(!CardSite::Tool.expands_inline());
    }

    #[test]
    fn plain_folder_and_checkout_subdirectory_have_different_roots() {
        assert!(rows("empty", &[]).is_empty());
        let folder = rows("work", &["work/client", "work/server"]);
        assert_eq!(folder[0].depth, 1);
        assert_eq!(folder[1].name.as_ref(), "server");
        let inner = rows("work/client/src", &["work/client", "work/client/src/lib"]);
        assert_eq!(inner[0].depth, 0);
        assert_eq!(inner[0].name.as_ref(), "client");
        assert_eq!(inner[1].depth, 1);
        assert_eq!(inner[1].name.as_ref(), "src/lib");
    }
}
