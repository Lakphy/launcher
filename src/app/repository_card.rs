//! The new-task greeting and workspace overview share a repository card.
//! Review uses the same cached data for its own repository picker.

use super::*;
use gpui_component::Disableable as _;
use gpui_component::button::Button;
use launcher_client::git::{RepoStatus, Repository};
use launcher_client::{WorkspaceOperation, WorkspaceResult};

mod actions;
mod picker;

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub(super) enum CardSite {
    Greeting,
    Overview,
}

impl CardSite {
    pub(super) fn right_panel(
        session: Option<&AgentSession>,
        visible: bool,
        active: Option<&RightPanelSurface>,
    ) -> Option<Self> {
        (visible && active.is_none() && session.is_none_or(|session| session.detail_loaded))
            .then_some(Self::Overview)
    }

    pub(super) fn slot_prefix(self) -> &'static str {
        match self {
            Self::Greeting => "greeting",
            Self::Overview => "right-panel",
        }
    }
}

pub(super) struct RepositoryCard {
    pub(super) activity_refresh: Option<(launcher_client::profiles::ServerKey, gpui::Task<()>)>,
    picker: picker::RepositoryPicker,
}

pub(super) struct RepositoryCache {
    pub(super) expanded: HashMap<CardSite, PathBuf>,
    queries: QueryCache<PathBuf, Snapshot>,
    requests: DiscoveryRequests<PathBuf>,
    visible: Option<(PathBuf, Arc<Snapshot>)>,
}

impl RepositoryCard {
    pub(super) fn new(cx: &mut Context<Launcher>) -> Self {
        Self {
            activity_refresh: None,
            picker: picker::RepositoryPicker::new(cx),
        }
    }
}

impl Default for RepositoryCache {
    fn default() -> Self {
        Self {
            expanded: HashMap::new(),
            queries: QueryCache::new(MAX_CACHED_WORKSPACES),
            requests: DiscoveryRequests::new(),
            visible: None,
        }
    }
}

impl RepositoryCache {
    pub(super) fn show(&mut self, path: &Path, snapshot: Arc<Snapshot>) {
        if self
            .snapshot(path)
            .is_some_and(|current| Arc::ptr_eq(current, &snapshot))
        {
            return;
        }
        self.visible = Some((path.to_owned(), snapshot));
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

    pub(super) fn checkout_branch(&self, workspace: &Path, root: &Path) -> Option<&str> {
        let snapshot = self.snapshot(workspace)?;
        let row = snapshot.rows.get(snapshot.index_of(root)?)?;
        Some(&row.status.as_ref()?.branch)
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
}

impl Launcher {
    pub(super) fn invalidate_repositories(&mut self, path: &PathBuf) {
        self.repository_card.activity_refresh = None;
        self.server.git.repositories.queries.invalidate(path);
    }
}

#[derive(Default)]
pub(super) struct Snapshot {
    rows: Vec<Row>,
    incomplete: bool,
    // Older daemons support task-level Git operations only. Keep the root
    // out of the repository picker and all repository-scoped RPCs.
    legacy_checkout: Option<PathBuf>,
}

struct Row {
    root: PathBuf,
    path: SharedString,
    label: SharedString,
    depth: usize,
    status: Option<RepoStatus>,
}

struct CardRows {
    indices: Vec<usize>,
    pinned_count: usize,
    remaining: usize,
}

impl Snapshot {
    /// Keep the snapshot in path order for review and binary search. Only
    /// build controls for the rows visible on this card.
    fn card_rows(&self, pinned: &[PathBuf], expanded: bool) -> CardRows {
        let mut seen = HashSet::new();
        let mut indices: Vec<_> = pinned
            .iter()
            .filter_map(|path| self.index_of(path))
            .filter(|index| seen.insert(*index))
            .collect();
        let pinned_count = indices.len();
        let remaining = self.rows.len().saturating_sub(pinned_count.max(1));
        if expanded {
            indices.extend((0..self.rows.len()).filter(|index| !seen.contains(index)));
        } else if pinned_count == 0 && self.has_repositories() {
            // Discovery puts the enclosing checkout first when one exists.
            indices.push(0);
        }
        CardRows {
            indices,
            pinned_count,
            remaining,
        }
    }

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

    fn legacy(workspace: &Path, checkout: Option<PathBuf>) -> Self {
        Self {
            incomplete: checkout.is_some(),
            legacy_checkout: checkout
                .filter(|root| !root.as_os_str().is_empty() && workspace.starts_with(root)),
            ..Self::default()
        }
    }

    pub(super) fn load(workspace: launcher_client::WorkspaceClient, cwd: PathBuf) -> Self {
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
                legacy_checkout: None,
            },
            Ok(WorkspaceResult::Branches { snapshot }) => {
                Self::legacy(&cwd, snapshot.map(|branch| branch.repository))
            }
            _ => Self {
                incomplete: true,
                ..Self::default()
            },
        }
    }
}

/// The two cards use flat workspace-relative labels. Keep the checkout
/// depth for indentation in the review picker.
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
        let label = root
            .strip_prefix(cwd)
            .ok()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::as_os_str)
            .or_else(|| root.file_name())
            .unwrap_or(root.as_os_str());
        rows.push(Row {
            root: root.clone(),
            label: label.to_string_lossy().into_owned().into(),
            path: root.to_string_lossy().into_owned().into(),
            depth: ancestors.len() + usize::from(folder_root),
            status,
        });
        ancestors.push(root);
    }
    rows
}

impl Launcher {
    fn legacy_workspace_checkout(&self, path: &Path) -> Option<&Path> {
        let root = self
            .server
            .git
            .repositories
            .snapshot(path)?
            .legacy_checkout
            .as_deref()?;
        (self.workspace_has_checkout() && self.repository_root(path) == root).then_some(root)
    }

    pub(super) fn toggle_pinned_repository(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        if let Some(index) = self
            .server
            .state
            .pinned_repositories
            .iter()
            .position(|path| path == &root)
        {
            self.server.state.pinned_repositories.remove(index);
        } else {
            self.server.state.pinned_repositories.push(root);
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
                .and_then(|path| self.server.git.repositories.snapshot(path))
                .is_some_and(|snapshot| snapshot.has_repositories())
    }

    /// Revealing details after using a terminal should pick up changes that
    /// didn't produce an agent activity. Don't restart an in-flight scan.
    pub(super) fn refresh_revealed_repositories(&mut self) {
        if let Some(path) = self.selected_workspace_path().map(Path::to_owned)
            && !self.server.git.repositories.is_loading(&path)
        {
            self.server.git.branch_snapshots.invalidate(&path);
            self.invalidate_repositories(&path);
        }
    }

    /// Review and the card share a single in-flight discovery per workspace.
    pub(super) fn request_repository_snapshot(
        &mut self,
        path: &PathBuf,
        cx: &mut Context<Self>,
    ) -> bool {
        let card = &mut self.server.git.repositories;
        let query = card.requests.read(&mut card.queries, path);
        let refreshing = !matches!(query, Query::Ready(_));
        match query {
            Query::Missing(token) => {
                let source = self.server.applied_connection();
                let workspace = launcher_client::WorkspaceClient::new(source.client.clone());
                let path = path.clone();
                let cwd = path.clone();
                cx.spawn(async move |launcher, cx| {
                    let snapshot = cx
                        .background_executor()
                        .spawn(async move { Snapshot::load(workspace, cwd) })
                        .await;
                    let _ = launcher.update(cx, |this, cx| {
                        if !this.server.accepts(&source) {
                            return;
                        }
                        let deferred = this.server.git.repositories.requests.finish(&token);
                        if this
                            .server
                            .git
                            .repositories
                            .queries
                            .fulfill(token, snapshot)
                            && this
                                .selected_workspace_path()
                                .or_else(|| this.selected_project().map(|p| p.path.as_path()))
                                == Some(path.as_path())
                        {
                            if let Some(result) = this.server.git.repositories.queries.peek(&path) {
                                let empty = !result.incomplete && !result.has_repositories();
                                this.server.git.repositories.show(&path, result);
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
            Query::Ready(snapshot) => card.show(path, snapshot),
            Query::Pending => {}
        }
        refreshing
    }

    pub(super) fn request_workspace_repositories(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<(PathBuf, bool)> {
        let project = self.selected_project().filter(|p| !p.is_projectless())?;
        let path = self
            .selected_workspace_path()
            .unwrap_or(&project.path)
            .to_owned();
        let refreshing = self.request_repository_snapshot(&path, cx);
        Some((path, refreshing))
    }

    pub(super) fn render_repository_card(
        &mut self,
        site: CardSite,
        width: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (path, refreshing) = self.request_workspace_repositories(cx)?;
        // Keep the previous results while refreshing, but never reuse another
        // workspace's tree (including when switching to a projectless draft).
        let card = &self.server.git.repositories;
        let snapshot = card.snapshot(&path)?.clone();
        let legacy = if snapshot.has_repositories() {
            None
        } else if site == CardSite::Overview {
            Some(self.legacy_workspace_checkout(&path)?)
        } else {
            return None;
        };
        let count = snapshot.rows.len();

        let theme = Theme::current(cx);
        let rem = window.rem_size();
        let layout = actions::RowLayout::for_width(site, width / f32::from(sp(1.0).to_pixels(rem)));
        let compact = layout.compact();
        let single = count == 1
            && !snapshot.incomplete
            && snapshot.rows[0].path.as_ref() == path.to_string_lossy().as_ref()
            && snapshot.rows[0].status.is_some();
        let prefix = site.slot_prefix();
        let server = self.server.key();
        let refresh_path = path.clone();
        let refresh = icon_button(
            SharedString::from(format!("{prefix}-refresh-repositories")),
            "icons/rotate-cw.svg",
            theme,
        )
        .track_focus(&self.transcript_control_focus(format!("{prefix}-refresh-repositories"), cx))
        .tab_index(0)
        .tab_stop(true)
        .flex_none()
        .tooltip(tr!("repositories.refresh"))
        .disabled(refreshing)
        .on_activation(cx, move |this, _, cx| {
            if !refreshing && this.server.key() == server {
                // The title bar and footer share a separate branch query.
                this.server.git.branch_snapshots.invalidate(&refresh_path);
                this.invalidate_repositories(&refresh_path);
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
            .pl(sp(14.0))
            .pr(px(6.0))
            .gap(sp(6.0))
            .bg(theme.overlay)
            .rounded_t(px(tokens::radius::concentric(tokens::radius::MD, 1.0)))
            .when(legacy.is_none(), |el| el.border_b_1())
            .border_color(theme.border);
        let mut container = div()
            .w_full()
            .when(site == CardSite::Greeting, |el| {
                el.mt(sp(20.0)).max_w(px(CONTENT_MAX_WIDTH))
            })
            .flex_none()
            .tab_group()
            .tab_stop(false)
            .flex()
            .flex_col()
            .min_h_0()
            .rounded(tokens::radius::md())
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.surface)
            .text_size(tokens::font::subhead())
            .line_height(tokens::font::subhead_line())
            .text_color(theme.text_secondary);

        if let Some(root) = legacy {
            let label: SharedString = root
                .file_name()
                .unwrap_or(root.as_os_str())
                .to_string_lossy()
                .into_owned()
                .into();
            let menu =
                self.repository_actions_menu(site, root, label.clone(), None, false, theme, cx)?;
            container = container.child(
                heading
                    .rounded_b(px(tokens::radius::concentric(tokens::radius::MD, 1.0)))
                    .child(icon("icons/git-branch.svg", 15.0, theme.text_secondary))
                    .child(div().flex_1().min_w_0().truncate().child(label))
                    .child(menu)
                    .child(refresh),
            );
        } else if single {
            let row = &snapshot.rows[0];
            let status = row.status.as_ref().unwrap();
            let controls = self.repository_controls(site, row, status, 0, layout, theme, cx);
            container = container
                .child(
                    heading
                        .child(branch_label(prefix, 0, status, !compact, theme))
                        .child(controls.remote)
                        .child(refresh),
                )
                .child(div().px(sp(14.0)).py(sp(11.0)).child(metrics(
                    prefix,
                    0,
                    status,
                    compact,
                    controls.reviews,
                    theme,
                )));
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
            let expanded = card.expanded.get(&site) == Some(&path);
            let display = snapshot.card_rows(&self.server.state.pinned_repositories, expanded);
            let row_height = sp(62.0).to_pixels(rem).ceil();
            let build_pin = |this: &Self, row: &Row, pinned: bool, cx: &mut Context<Self>| {
                let root = row.root.clone();
                let id = format!("{prefix}-repository-pin-{}", row.path);
                let focus = this.transcript_control_focus(&id, cx);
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
                repository_button(SharedString::from(id), &focus, false, &theme)
                    .toggled(pinned)
                    .size(sp(23.0))
                    .when(pinned, |el| el.bg(theme.overlay))
                    .tooltip(tip)
                    .child(icon("icons/pin.svg", 13.0, glyph_color))
                    .on_activation(cx, move |this, _, cx| {
                        if this.server.key() == server {
                            this.toggle_pinned_repository(root.clone(), cx);
                        }
                    })
            };

            for (position, index) in display.indices.into_iter().enumerate() {
                let row = &snapshot.rows[index];
                let controls = row.status.as_ref().map(|status| {
                    self.repository_controls(site, row, status, index, layout, theme, cx)
                });
                let pin =
                    (count > 1).then(|| build_pin(self, row, position < display.pinned_count, cx));
                let separator = match position {
                    0 => None,
                    i if i == display.pinned_count => Some((0.0, theme.border_strong)),
                    _ => Some((14.0, theme.border)),
                };
                container = container.child(repository_row(
                    prefix, row, index, row_height, layout, separator, controls, pin, theme,
                ));
            }
            if display.remaining > 0 {
                let id = format!("{prefix}-toggle-repositories");
                let focus = self.transcript_control_focus(&id, cx);
                let (glyph, label) = if expanded {
                    ("icons/chevron-up.svg", tr!("repositories.collapse"))
                } else {
                    (
                        "icons/chevron-down.svg",
                        tr!("repositories.expand", count = display.remaining),
                    )
                };
                let toggle = button(
                    SharedString::from(id),
                    ButtonVariant::Ghost,
                    ButtonSize::Sm,
                    false,
                    &theme,
                )
                .track_focus(&focus)
                .aria_expanded(expanded)
                .accessibility_label(label.clone())
                .w_full()
                .h(sp(32.0))
                .flex_none()
                .gap(sp(4.0))
                .rounded(px(0.0))
                .rounded_b(px(tokens::radius::concentric(tokens::radius::MD, 1.0)))
                .child(icon(glyph, 14.0, theme.text_secondary))
                .child(label)
                .on_activation(cx, move |this, _, cx| {
                    if this.server.key() != server {
                        return;
                    }
                    if expanded {
                        this.server.git.repositories.expanded.remove(&site);
                    } else {
                        this.server
                            .git
                            .repositories
                            .expanded
                            .insert(site, path.clone());
                    }
                    cx.notify();
                });
                container = container.child(
                    div()
                        .w_full()
                        .flex_none()
                        .border_t_1()
                        .border_color(theme.border)
                        .child(toggle),
                );
            }
        }
        Some(container.into_any_element())
    }
}

/// Keep the compact repository actions aligned at every font scale.
fn repository_button(
    id: SharedString,
    focus: &FocusHandle,
    disabled: bool,
    theme: &Theme,
) -> Button {
    button(id, ButtonVariant::Ghost, ButtonSize::Sm, disabled, theme)
        .track_focus(focus)
        .compact()
        .flex_none()
        .h(sp(23.0))
        .min_w(sp(23.0))
        .px_0()
        .text_color(theme.text_secondary)
}

fn branch_label(
    prefix: &'static str,
    index: usize,
    status: &RepoStatus,
    show_upstream: bool,
    theme: Theme,
) -> Stateful<Div> {
    // A detached checkout uses "HEAD · <short oid>". Keep the identifying
    // part visible even when there is only room for a few characters.
    let branch = if show_upstream {
        status.branch.as_str()
    } else {
        status
            .branch
            .strip_prefix("HEAD · ")
            .unwrap_or(&status.branch)
    };
    let label = match &status.upstream {
        Some(upstream) => format!("{} → {upstream}", status.branch),
        None => status.branch.clone(),
    };
    div()
        .id(SharedString::from(format!(
            "{prefix}-repository-branch-{index}"
        )))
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
                .child(branch.to_owned()),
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
    index: usize,
    height: Pixels,
    layout: actions::RowLayout,
    separator: Option<(f32, Hsla)>,
    controls: Option<actions::RowControls>,
    pin: Option<Button>,
    theme: Theme,
) -> AnyElement {
    let compact = layout.compact();
    let mut body = div()
        .id(SharedString::from(format!("{prefix}-repository-{index}")))
        .relative()
        .flex()
        .flex_col()
        .justify_center()
        .w_full()
        .h(height)
        .flex_none()
        .px(sp(14.0))
        .gap(sp(3.0))
        .when_some(separator, |el, (inset, color)| {
            el.child(
                div()
                    .absolute()
                    .top_0()
                    .left(sp(inset))
                    .right(sp(inset))
                    .h(px(1.0))
                    .bg(color),
            )
        });
    let name = div()
        .id(SharedString::from(format!(
            "{prefix}-repository-name-{index}"
        )))
        .flex()
        .items_center()
        .gap(sp(6.0))
        .min_w_0()
        .w(gpui::relative(if compact { 0.40 } else { 0.37 }))
        .text_color(theme.text)
        .font_weight(FontWeight::SEMIBOLD)
        .tooltip(Tooltip::text(row.path.clone()))
        .child(icon("icons/folder.svg", 14.0, theme.text_tertiary))
        .child(div().min_w_0().truncate().child(row.label.clone()));
    let line = div()
        .flex()
        .w_full()
        .items_center()
        .gap(sp(if compact { 3.0 } else { 6.0 }))
        .child(name);
    if let (Some(status), Some(controls)) = (&row.status, controls) {
        let show_upstream = layout == actions::RowLayout::Full;
        body = body
            .child(
                line.child(branch_label(prefix, index, status, show_upstream, theme).justify_end())
                    .child(controls.remote)
                    .children(pin),
            )
            .child(metrics(
                prefix,
                index,
                status,
                compact,
                controls.reviews,
                theme,
            ));
    } else {
        body = body.child(line.child(div().flex_1()).children(pin)).child(
            div()
                .text_color(theme.warning)
                .child(tr_cow!("repositories.failed")),
        );
    }
    body.into_any_element()
}

/// The left group is measured in commits; the right group is measured in
/// added and deleted lines for uncommitted and staged changes.
fn metrics(
    prefix: &'static str,
    index: usize,
    status: &RepoStatus,
    compact: bool,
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
    let gutter = sp(if compact { 6.0 } else { 14.0 });
    let mut commits = div()
        .id(SharedString::from(format!(
            "{prefix}-upstream-commits-{index}"
        )))
        .min_w_0()
        .w(gpui::relative(if compact { 0.34 } else { 0.40 }))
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
        .child(v_divider(theme.border_strong).h(sp(12.0)))
        .child(reviews.pl(gutter))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_visible_loaded_overview_shows_the_panel_card() {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        assert_eq!(
            CardSite::right_panel(None, true, None),
            Some(CardSite::Overview)
        );
        assert_eq!(CardSite::right_panel(None, false, None), None);
        for started in [false, true] {
            if started {
                session.begin_turn("check the branch");
            }
            assert_eq!(
                CardSite::right_panel(Some(&session), true, None),
                Some(CardSite::Overview)
            );
            assert_eq!(CardSite::right_panel(Some(&session), false, None), None);
        }
        session.detail_loaded = false;
        assert_eq!(CardSite::right_panel(Some(&session), true, None), None);
    }

    #[test]
    fn every_tool_tab_uses_the_full_surface_without_a_repository_strip() {
        use RightPanelSurface::*;
        let session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        for tab in [
            Files,
            File("src/main.rs".into()),
            Diff,
            Terminal(Uuid::new_v4()),
            Browser(Uuid::new_v4()),
            SubagentHistory,
            BackgroundWork {
                key: BackgroundWorkKey::new(BackgroundWorkKind::Process, "process-1"),
                title: "build".into(),
            },
        ] {
            assert_eq!(
                CardSite::right_panel(Some(&session), true, Some(&tab)),
                None,
                "{tab:?}"
            );
        }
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
    fn legacy_checkout_only_exposes_task_actions_for_an_enclosing_repository() {
        let workspace = Path::new("work/app");
        for root in ["work", "work/app"] {
            let snapshot = Snapshot::legacy(workspace, Some(root.into()));
            assert_eq!(snapshot.legacy_checkout.as_deref(), Some(Path::new(root)));
            assert!(snapshot.incomplete);
            assert!(!snapshot.has_repositories());
            assert!(snapshot.preferred().is_none());
        }
        for root in [
            None,
            Some("".into()),
            Some("work/app/child".into()),
            Some("other".into()),
        ] {
            assert!(Snapshot::legacy(workspace, root).legacy_checkout.is_none());
        }
    }

    #[test]
    fn empty_discovery_never_shows_git_controls_even_if_the_scan_was_partial() {
        for incomplete in [false, true] {
            let mut snapshot = Snapshot {
                incomplete,
                ..Snapshot::default()
            };
            assert!(!snapshot.has_repositories());
            assert!(snapshot.legacy_checkout.is_none());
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
            ..Snapshot::default()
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
                .map(|row| row.label.as_ref())
                .collect::<Vec<&str>>(),
            ["app", "api", "api/vendor/core", "api-v2", "frontend/core"]
        );
        assert_eq!(
            tree.iter().map(|row| row.depth).collect::<Vec<_>>(),
            [0, 1, 2, 1, 1]
        );
    }

    #[test]
    fn cards_default_to_the_enclosing_checkout_or_first_available_repository() {
        for (workspace, paths) in [
            ("app", ["app", "app/api"]),
            ("app/src", ["app", "app/src/tools"]),
            ("work", ["work/apps/ui", "work/tools/ui"]),
        ] {
            let snapshot = Snapshot {
                rows: rows(workspace, &paths),
                ..Snapshot::default()
            };
            let stale = [PathBuf::from("other/project")];
            let collapsed = snapshot.card_rows(&stale, false);
            assert_eq!(collapsed.indices, [0]);
            assert_eq!(collapsed.pinned_count, 0);
            assert_eq!(collapsed.remaining, 1);
            assert_eq!(snapshot.card_rows(&stale, true).indices, [0, 1]);
        }
    }

    #[test]
    fn both_card_states_show_all_valid_pins_once_and_in_pin_order() {
        let snapshot = Snapshot {
            rows: rows(
                "app",
                &[
                    "app",
                    "app/a",
                    "app/a/core",
                    "app/b",
                    "app/c",
                    "app/d",
                    "app/e",
                ],
            ),
            incomplete: true,
            ..Snapshot::default()
        };
        let pins = [
            "app/e", "other", "app/d", "app/e", "app/a", "app/b", "app/c",
        ]
        .map(PathBuf::from);
        let collapsed = snapshot.card_rows(&pins, false);
        assert_eq!(collapsed.indices, [6, 5, 1, 3, 4]);
        assert_eq!(collapsed.pinned_count, 5);
        assert_eq!(collapsed.remaining, 2);
        let expanded = snapshot.card_rows(&pins, true);
        assert_eq!(expanded.indices, [6, 5, 1, 3, 4, 0, 2]);
        assert_eq!(expanded.pinned_count, 5);
        assert_eq!(expanded.remaining, 2);
        assert_eq!(snapshot.rows[2].label.as_ref(), "a/core");
        assert_eq!(snapshot.card_rows(&[], false).indices, [0]);
    }

    #[test]
    fn no_disclosure_when_every_repository_is_already_visible() {
        for expanded in [false, true] {
            let mut snapshot = Snapshot::default();
            assert_eq!(snapshot.card_rows(&[], expanded).remaining, 0);
            snapshot.rows = rows("app", &["app"]);
            let single = snapshot.card_rows(&[], expanded);
            assert_eq!(single.indices, [0]);
            assert_eq!(single.remaining, 0);
            snapshot.rows = rows("app", &["app", "app/api"]);
            let all = snapshot.card_rows(&["app/api".into(), "app".into()], expanded);
            assert_eq!(all.indices, [1, 0]);
            assert_eq!(all.remaining, 0);
        }
    }

    #[test]
    fn plain_folder_and_checkout_subdirectory_have_different_roots() {
        assert!(rows("empty", &[]).is_empty());
        let folder = rows("work", &["work/client", "work/server"]);
        assert_eq!(folder[0].depth, 1);
        assert_eq!(folder[1].label.as_ref(), "server");
        let inner = rows("work/client/src", &["work/client", "work/client/src/lib"]);
        assert_eq!(inner[0].depth, 0);
        assert_eq!(inner[0].label.as_ref(), "client");
        assert_eq!(inner[1].depth, 1);
        assert_eq!(inner[1].label.as_ref(), "lib");
    }
}
