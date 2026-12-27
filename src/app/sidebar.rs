use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, Datelike, Days, Local, NaiveDate, Utc};
use gpui::actions;

use super::*;
use crate::platform::key_binding;

actions!(launcher_sidebar, [CancelSessionRename]);

const SESSION_RENAME_PARENT_CONTEXT: &str = "SessionRename";
const SESSION_RENAME_FIELD_CONTEXT: &str = "SessionRename > TextInput";

/// Only one pass over the project list may be in flight. An invalidation
/// stops the old pass between RPCs and lets the next frame start a fresh one.
#[derive(Default)]
pub(super) struct SidebarBranchScan {
    fingerprint: Cell<Option<u64>>,
    generation: Arc<AtomicU64>,
    running: Cell<bool>,
}

impl SidebarBranchScan {
    pub(super) fn invalidate(&self) {
        if self.fingerprint.take().is_some() {
            self.generation.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn begin(&self, fingerprint: u64) -> Option<u64> {
        if self.fingerprint.get() == Some(fingerprint) {
            return None;
        }
        if self.running.replace(true) {
            self.invalidate();
            return None;
        }
        self.fingerprint.set(Some(fingerprint));
        Some(self.generation.load(Ordering::Relaxed))
    }

    fn finish(&self, generation: u64) -> bool {
        self.running.set(false);
        self.generation.load(Ordering::Relaxed) == generation
    }
}

/// Keep Escape inside the focused inline editor so it cancels the rename,
/// rather than falling through to the window-wide Stop action.
pub fn init(cx: &mut App) {
    cx.bind_keys([key_binding(
        "escape",
        CancelSessionRename,
        Some(SESSION_RENAME_FIELD_CONTEXT),
        cx,
    )]);
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) enum SessionDateGroup {
    Today,
    Yesterday,
    ThisWeek,
    ThisMonth,
    ThisYear,
    More,
}

impl SessionDateGroup {
    const ALL: [Self; 6] = [
        Self::Today,
        Self::Yesterday,
        Self::ThisWeek,
        Self::ThisMonth,
        Self::ThisYear,
        Self::More,
    ];

    fn index(self) -> usize {
        match self {
            Self::Today => 0,
            Self::Yesterday => 1,
            Self::ThisWeek => 2,
            Self::ThisMonth => 3,
            Self::ThisYear => 4,
            Self::More => 5,
        }
    }

    fn label(self) -> String {
        match self {
            Self::Today => tr!("sidebar.today"),
            Self::Yesterday => tr!("sidebar.yesterday"),
            Self::ThisWeek => tr!("sidebar.this_week"),
            Self::ThisMonth => tr!("sidebar.this_month"),
            Self::ThisYear => tr!("sidebar.this_year"),
            Self::More => tr!("sidebar.more"),
        }
    }
}

/// Stable identity for a collapsible sidebar section. Keeping both variants in
/// one set preserves each view's disclosure state when the user switches
/// between Project and Updated grouping.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) enum SidebarGroup {
    Updated(SessionDateGroup),
    Project(Uuid),
    Projectless,
}

impl SidebarGroup {
    fn element_key(self) -> SharedString {
        match self {
            Self::Updated(group) => format!("updated-{}", group.index()).into(),
            Self::Project(project_id) => format!("project-{project_id}").into(),
            Self::Projectless => "projectless".into(),
        }
    }

    fn mix_fingerprint(self, fingerprint: u64) -> u64 {
        match self {
            Self::Updated(group) => mix(fingerprint, group.index() as u64 + 1),
            Self::Project(project_id) => mix_uuid(mix(fingerprint, 0x100), project_id),
            Self::Projectless => mix(fingerprint, 0x200),
        }
    }
}

fn sidebar_grouping_label(grouping: SidebarGrouping) -> String {
    match grouping {
        SidebarGrouping::Project => tr!("sidebar.grouping_project"),
        SidebarGrouping::Updated => tr!("sidebar.grouping_updated"),
    }
}

fn sidebar_ordering_label(ordering: SidebarOrdering) -> String {
    match ordering {
        SidebarOrdering::Newest => tr!("sidebar.ordering_newest"),
        SidebarOrdering::Oldest => tr!("sidebar.ordering_oldest"),
    }
}

fn session_date_group(timestamp: u64, today: NaiveDate) -> SessionDateGroup {
    let session_date = i64::try_from(timestamp)
        .ok()
        .and_then(|timestamp| DateTime::<Utc>::from_timestamp(timestamp, 0))
        .map(|timestamp| timestamp.with_timezone(&Local).date_naive())
        .unwrap_or(today);
    session_date_group_for_dates(session_date, today)
}

fn session_date_group_for_dates(session_date: NaiveDate, today: NaiveDate) -> SessionDateGroup {
    if session_date >= today {
        return SessionDateGroup::Today;
    }

    if today.pred_opt() == Some(session_date) {
        return SessionDateGroup::Yesterday;
    }

    let week_start = today
        .checked_sub_days(Days::new(today.weekday().num_days_from_monday().into()))
        .unwrap_or(today);
    if session_date >= week_start {
        return SessionDateGroup::ThisWeek;
    }

    if session_date.year() == today.year() && session_date.month() == today.month() {
        return SessionDateGroup::ThisMonth;
    }

    if session_date.year() == today.year() {
        return SessionDateGroup::ThisYear;
    }

    SessionDateGroup::More
}

fn session_group_header(theme: &Theme) -> Div {
    div()
        .h(px(SIDEBAR_GROUP_HEADER_HEIGHT))
        .px(tokens::space::sm())
        .flex()
        .items_center()
        .text_size(tokens::font::subhead())
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.text_tertiary)
}

fn sidebar_show_more_button(
    group: SidebarGroup,
    focus: &FocusHandle,
    theme: &Theme,
    cx: &App,
) -> gpui_component::button::Button {
    use gpui_component::button::{ButtonCustomVariant, ButtonVariants as _};
    button(
        SharedString::from(format!("sidebar-show-more-{}", group.element_key())),
        ButtonVariant::Ghost,
        ButtonSize::Sm,
        false,
        theme,
    )
    .custom(
        ButtonCustomVariant::new(cx)
            .foreground(theme.text_tertiary)
            .hover_foreground(theme.text),
    )
    .track_focus(focus)
    .px_0()
    .flex_none()
    .label(tr_cow!("sidebar.show_more"))
}

fn append_sidebar_group_rows(
    rows: &mut Vec<SidebarRow>,
    group: SidebarGroup,
    sessions: &[Uuid],
    collapsed: bool,
    show_more: bool,
) {
    if sessions.is_empty() && !show_more {
        return;
    }

    rows.push(SidebarRow::Header(group));
    if !collapsed {
        rows.extend(sessions.iter().copied().map(SidebarRow::Session));
        if show_more {
            rows.push(SidebarRow::ShowMore(group));
        }
    }
    rows.push(SidebarRow::GroupSpacer);
}

fn updater_button_available_content(
    foreground: Hsla,
    label: SharedString,
    label_reveal: f32,
) -> Div {
    div()
        .relative()
        .size_full()
        .child(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .opacity(1.0 - label_reveal)
                .child(icon("icons/download.svg", 12.0, foreground)),
        )
        .child(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .whitespace_nowrap()
                .opacity(label_reveal)
                .child(label),
        )
}

/// Height of a session card plus the separation reserved beneath it in the
/// virtualized sidebar list. Keep the gap inside the list row so measured and
/// estimated heights stay identical for off-screen sessions.
const SIDEBAR_SESSION_CARD_HEIGHT: f32 = 51.0;
const SIDEBAR_SESSION_ROW_GAP: f32 = 1.0;
const SIDEBAR_SESSION_ROW_HEIGHT: f32 = SIDEBAR_SESSION_CARD_HEIGHT + SIDEBAR_SESSION_ROW_GAP;
const SIDEBAR_GROUP_HEADER_HEIGHT: f32 = 28.0;
const SIDEBAR_GROUP_HEADER_BOTTOM_GAP: f32 = 2.0;
const SIDEBAR_SHOW_MORE_ROW_HEIGHT: f32 = 30.0;
const SIDEBAR_GROUP_SPACER_HEIGHT: f32 = 10.0;
const SIDEBAR_GROUP_GUIDE_X: f32 = 15.0;
const SIDEBAR_GROUP_CHILD_PADDING: f32 = 28.0;
const SIDEBAR_PROJECT_RECENT_WINDOW_SECONDS: u64 = 3 * 24 * 60 * 60;
const SIDEBAR_PROJECT_REVEAL_BATCH: usize = 30;

/// The session row's trailing time: how long the live turn has been working,
/// or how long ago the agent last replied. A session that has never replied
/// shows nothing.
pub(super) fn session_time_label(session: &AgentSession, now: u64) -> Option<String> {
    if session.status == SessionStatus::Background {
        return Some(tr!("sidebar.status_background"));
    }
    if session.is_busy()
        && let Some(turn) = session
            .turns
            .last()
            .filter(|turn| turn.status == TurnStatus::Running)
    {
        return Some(tr!(
            "sidebar.working",
            elapsed = format_working_elapsed(now.saturating_sub(turn.started_at))
        ));
    }
    session
        .last_reply_at
        .map(|last_reply_at| format_time_ago(now.saturating_sub(last_reply_at)))
}

/// Row builders run for every visible (and measured) row. Store only stable
/// IDs and positions here. Titles, status and unread state stay live.
#[derive(Default)]
pub(super) struct SidebarSnapshot {
    rows: Vec<SidebarRow>,
    sessions: HashMap<Uuid, usize>,
    projects: HashMap<Uuid, usize>,
    collapsed_members: HashMap<SidebarGroup, Vec<Uuid>>,
}

impl SidebarSnapshot {
    fn indexed(sessions: &[AgentSession], projects: &[Project]) -> Self {
        Self {
            sessions: sessions
                .iter()
                .enumerate()
                .filter(|(_, session)| session.has_started())
                .map(|(index, session)| (session.id, index))
                .collect(),
            projects: projects
                .iter()
                .enumerate()
                .map(|(index, project)| (project.id, index))
                .collect(),
            ..Default::default()
        }
    }

    fn session<'a>(&self, sessions: &'a [AgentSession], id: Uuid) -> Option<&'a AgentSession> {
        sessions
            .get(*self.sessions.get(&id)?)
            .filter(|session| session.id == id)
    }

    fn project<'a>(&self, projects: &'a [Project], id: Uuid) -> Option<&'a Project> {
        projects
            .get(*self.projects.get(&id)?)
            .filter(|project| project.id == id)
    }
}

fn sidebar_index_fingerprint(
    mut fingerprint: u64,
    sessions: &[AgentSession],
    projects: &[Project],
    grouping: SidebarGrouping,
    now: u64,
) -> u64 {
    for (index, session) in sessions.iter().enumerate() {
        if !session.has_started() {
            continue;
        }
        // Inserting a blank draft shifts later indexes even when the visible
        // sessions and their order are unchanged.
        fingerprint = mix(fingerprint, index as u64);
        fingerprint = mix_uuid(fingerprint, session.id);
        fingerprint = mix_uuid(fingerprint, session.project_id);
        let timestamp = sidebar_session_timestamp(session);
        fingerprint = mix(fingerprint, timestamp);
        if grouping == SidebarGrouping::Project {
            fingerprint = mix(
                fingerprint,
                u64::from(timestamp >= now.saturating_sub(SIDEBAR_PROJECT_RECENT_WINDOW_SECONDS)),
            );
        }
    }
    // The date view also uses this index for project labels.
    for project in projects {
        fingerprint = mix_uuid(fingerprint, project.id);
        fingerprint = mix(fingerprint, u64::from(project.is_projectless()));
    }
    fingerprint
}

/// Recency for sidebar ordering and date groups. A submitted turn promotes the
/// task immediately, while metadata edits such as a rename do not; a task with
/// no turns stays anchored to when it was created.
fn sidebar_session_timestamp(session: &AgentSession) -> u64 {
    session.last_reply_at.unwrap_or(session.created_at)
}

fn sort_sidebar_sessions(sessions: &mut Vec<&AgentSession>, ordering: SidebarOrdering) {
    match ordering {
        SidebarOrdering::Newest => {
            sessions.sort_by_key(|session| std::cmp::Reverse(sidebar_session_timestamp(session)))
        }
        SidebarOrdering::Oldest => {
            sessions.sort_by_key(|session| sidebar_session_timestamp(session))
        }
    }
}

fn project_sidebar_groups(
    sessions: &[&AgentSession],
    projectless_project_ids: &HashSet<Uuid>,
) -> Vec<(SidebarGroup, Vec<Uuid>)> {
    let mut groups: Vec<(SidebarGroup, Vec<Uuid>)> = Vec::new();
    let mut indexes = HashMap::new();
    let mut projectless_sessions = Vec::new();
    for session in sessions {
        if projectless_project_ids.contains(&session.project_id) {
            projectless_sessions.push(session.id);
            continue;
        }
        let index = *indexes.entry(session.project_id).or_insert_with(|| {
            let index = groups.len();
            groups.push((SidebarGroup::Project(session.project_id), Vec::new()));
            index
        });
        groups[index].1.push(session.id);
    }
    if !projectless_sessions.is_empty() {
        groups.push((SidebarGroup::Projectless, projectless_sessions));
    }
    groups
}

fn visible_project_sessions(
    sessions: &[Uuid],
    session_timestamps: &HashMap<Uuid, u64>,
    recent_cutoff: u64,
    revealed_older_sessions: usize,
) -> (Vec<Uuid>, bool) {
    let mut visible = Vec::with_capacity(sessions.len());
    let mut older_seen = 0usize;
    for session_id in sessions {
        let recent = session_timestamps
            .get(session_id)
            .is_some_and(|timestamp| *timestamp >= recent_cutoff);
        if recent || older_seen < revealed_older_sessions {
            visible.push(*session_id);
        }
        if !recent {
            older_seen = older_seen.saturating_add(1);
        }
    }
    (visible, older_seen > revealed_older_sessions)
}

fn persisted_sidebar_branch_label(workspace: &SessionWorkspace) -> Option<&str> {
    match workspace {
        SessionWorkspace::Local => None,
        SessionWorkspace::NewWorktree { base_branch } => base_branch.as_deref(),
        SessionWorkspace::Worktree { branch, .. } => Some(branch.as_str()),
    }
    .filter(|branch| !branch.is_empty())
}

/// Compact "how long ago" for the sidebar: "just now", then one coarse unit —
/// "5m", "3h", "420d". Days are the largest unit so a glance still reads as a
/// count rather than a date.
pub(super) fn format_time_ago(seconds: u64) -> String {
    match seconds {
        0..=59 => tr!("sidebar.just_now"),
        60..=3_599 => tr!("sidebar.minutes_ago", count = seconds / 60),
        3_600..=86_399 => tr!("sidebar.hours_ago", count = seconds / 3_600),
        _ => tr!("sidebar.days_ago", count = seconds / 86_400),
    }
}

/// One row of the virtualized sidebar session history.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SidebarRow {
    /// Group header. Updated grouping puts the sidebar actions on the first
    /// header; project grouping puts them on the history label.
    Header(SidebarGroup),
    /// A started session.
    Session(Uuid),
    /// Reveals the next batch of older sessions in a project section.
    ShowMore(SidebarGroup),
    /// Spacing between date groups.
    GroupSpacer,
}

fn sidebar_session_row_index(rows: &[SidebarRow], session_id: Uuid) -> Option<usize> {
    rows.iter()
        .position(|row| *row == SidebarRow::Session(session_id))
}

fn sidebar_row_height(row: SidebarRow) -> Pixels {
    px(match row {
        SidebarRow::Header(_) => SIDEBAR_GROUP_HEADER_HEIGHT + SIDEBAR_GROUP_HEADER_BOTTOM_GAP,
        SidebarRow::Session(_) => SIDEBAR_SESSION_ROW_HEIGHT,
        SidebarRow::ShowMore(_) => SIDEBAR_SHOW_MORE_ROW_HEIGHT,
        SidebarRow::GroupSpacer => SIDEBAR_GROUP_SPACER_HEIGHT,
    })
}

fn sidebar_bottom_aligned_offset(
    rows: &[SidebarRow],
    target: usize,
    viewport_height: Pixels,
) -> ListOffset {
    let mut item_ix = target;
    let mut height = sidebar_row_height(rows[target]);
    while item_ix > 0 && height < viewport_height {
        item_ix -= 1;
        height += sidebar_row_height(rows[item_ix]);
    }
    ListOffset {
        item_ix,
        offset_in_item: (height - viewport_height).max(Pixels::ZERO),
    }
}

fn reveal_sidebar_list_row(list: &ListState, rows: &[SidebarRow], index: usize) {
    let viewport = list.viewport_bounds();
    if viewport.size.height <= Pixels::ZERO {
        return;
    }
    if let Some(item) = list.bounds_for_item(index) {
        if item.top() >= viewport.top() && item.bottom() <= viewport.bottom() {
            return;
        }
        list.scroll_to_reveal_item(index);
    } else if index <= list.logical_scroll_top().item_ix {
        list.scroll_to(ListOffset {
            item_ix: index,
            offset_in_item: Pixels::ZERO,
        });
    } else {
        // Off-screen rows have not necessarily been measured yet. Their
        // sidebar heights are fixed, so align a lower target to the viewport
        // bottom just like scrollIntoView({ block: "nearest" }).
        list.scroll_to(sidebar_bottom_aligned_offset(
            rows,
            index,
            viewport.size.height,
        ));
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CollapsedGroupAttention {
    Failed,
    Waiting,
    Unread,
}

impl CollapsedGroupAttention {
    fn merge(current: Option<Self>, next: Self) -> Option<Self> {
        match (current, next) {
            (Some(Self::Failed), _) | (_, Self::Failed) => Some(Self::Failed),
            (Some(Self::Waiting), _) | (_, Self::Waiting) => Some(Self::Waiting),
            _ => Some(Self::Unread),
        }
    }
}

fn session_attention_indicator(
    status: SessionStatus,
    unread: bool,
) -> Option<CollapsedGroupAttention> {
    match status {
        SessionStatus::Failed => Some(CollapsedGroupAttention::Failed),
        SessionStatus::Waiting => Some(CollapsedGroupAttention::Waiting),
        SessionStatus::Idle if unread => Some(CollapsedGroupAttention::Unread),
        _ => None,
    }
}

impl Launcher {
    // ── Sidebar ────────────────────────────────────────────────────────────

    fn render_sidebar_header_actions(&self, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        let menu = self.menu_handle("sidebar-options", cx);
        let menu_open = menu.is_open();
        let weak = cx.entity().downgrade();
        let grouping = self.device.read().sidebar_grouping;
        let ordering = self.device.read().sidebar_ordering;
        let options = dropdown_menu(
            icon_button("sidebar-options", "icons/list-filter.svg", theme)
                .track_focus(menu.trigger_focus())
                .aria_expanded(menu_open)
                .when(menu_open, |element| element.bg(theme.overlay_strong))
                .tooltip(tr!("sidebar.options")),
            "sidebar-options-menu",
            &menu,
            MenuAlign::BelowLeft,
            move |_| {
                let grouping_weak = weak.clone();
                let ordering_weak = weak.clone();
                vec![
                    MenuItem::submenu_with_value(
                        tr!("sidebar.grouping"),
                        sidebar_grouping_label(grouping),
                        move |_| {
                            let project_weak = grouping_weak.clone();
                            let updated_weak = grouping_weak.clone();
                            vec![
                                MenuItem::new(tr!("sidebar.grouping_project"), move |_, cx| {
                                    let _ = project_weak.update(cx, |this, cx| {
                                        this.set_sidebar_grouping(SidebarGrouping::Project, cx);
                                    });
                                })
                                .selected(grouping == SidebarGrouping::Project),
                                MenuItem::new(tr!("sidebar.grouping_updated"), move |_, cx| {
                                    let _ = updated_weak.update(cx, |this, cx| {
                                        this.set_sidebar_grouping(SidebarGrouping::Updated, cx);
                                    });
                                })
                                .selected(grouping == SidebarGrouping::Updated),
                            ]
                        },
                    ),
                    MenuItem::submenu_with_value(
                        tr!("sidebar.ordering"),
                        sidebar_ordering_label(ordering),
                        move |_| {
                            let newest_weak = ordering_weak.clone();
                            let oldest_weak = ordering_weak.clone();
                            vec![
                                MenuItem::new(tr!("sidebar.ordering_newest"), move |_, cx| {
                                    let _ = newest_weak.update(cx, |this, cx| {
                                        this.set_sidebar_ordering(SidebarOrdering::Newest, cx);
                                    });
                                })
                                .selected(ordering == SidebarOrdering::Newest),
                                MenuItem::new(tr!("sidebar.ordering_oldest"), move |_, cx| {
                                    let _ = oldest_weak.update(cx, |this, cx| {
                                        this.set_sidebar_ordering(SidebarOrdering::Oldest, cx);
                                    });
                                })
                                .selected(ordering == SidebarOrdering::Oldest),
                            ]
                        },
                    ),
                ]
            },
        );
        let add_project = icon_button("add-project", "icons/folder-new.svg", theme)
            .tooltip(tr!("project.new_project"))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_activation(cx, |this, _, cx| this.add_project(cx));

        div()
            .flex()
            .items_center()
            .gap(px(2.0))
            .child(options)
            .child(add_project)
    }

    /// Section label for project-grouped history. The row itself is not a
    /// control: no focus, click, key activation, or hover treatment. The
    /// option and new-project buttons on the right keep their own keyboard
    /// and pointer behavior.
    fn render_sidebar_history_label(&self, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        div()
            .flex_none()
            .w_full()
            .px(px(sidebar_ui::PADDING_X))
            .pb(px(SIDEBAR_GROUP_HEADER_BOTTOM_GAP))
            .child(
                session_group_header(&theme)
                    .w_full()
                    .gap(px(8.0))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .child(tr_cow!("sidebar.task_history")),
                    )
                    .child(self.render_sidebar_header_actions(cx)),
            )
    }

    fn render_sidebar_new_session(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = Theme::current(cx);
        sidebar_ui::nav_item(
            "sidebar-new-session",
            "icons/compose.svg",
            tr!("menu.new_task"),
            false,
            &theme,
        )
        .on_activation(cx, |this, window, cx| {
            this.new_session_action(&NewSession, window, cx);
        })
    }

    fn render_dashboard_link(&self, link: DashboardLink, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = Theme::current(cx);
        sidebar_ui::nav_item(
            link.page.sidebar_item_id(),
            link.icon,
            crate::i18n::translate(link.label_key),
            self.active_page == Some(link.page),
            &theme,
        )
        .on_activation(cx, move |this, window, cx| {
            this.open_dashboard(link.page, window, cx);
        })
    }

    fn start_available_update(&mut self, cx: &mut Context<Self>) {
        if self.updater_status != crate::updater::UpdateStatus::Available {
            return;
        }
        self.prepare_desktop_update(None, cx);
    }

    pub(super) fn prepare_desktop_update(&mut self, install: Option<Uuid>, cx: &mut Context<Self>) {
        let exit = &cx.global::<Desktop>().exit;
        if exit.checking || exit.child_drain.is_some() {
            #[cfg(target_os = "macos")]
            if let Some(id) = install
                && let Some(updater) = cx
                    .try_global::<crate::updater::UpdaterState>()
                    .and_then(|state| state.0.as_ref())
            {
                updater.finish_install(id, false);
            }
            return;
        }
        let Some(daemon) = self.exit_plan(cx).child else {
            self.install_checked_update(install, Vec::new(), None, cx);
            return;
        };
        cx.global_mut::<Desktop>().exit.checking = true;
        cx.spawn(async move |this, cx| {
            let (blockers, reservation) = cx
                .background_executor()
                .spawn(async move {
                    // Sparkle still needs to download. Reserve the child only
                    // at its final install callback, including manual updates.
                    if cfg!(target_os = "macos") && install.is_none() {
                        return daemon.child_blockers().map(|blockers| (blockers, None));
                    }
                    daemon.drain_child(&[]).map(|result| match result {
                        launcher_client::ChildShutdown::Blocked(blockers) => (blockers, None),
                        launcher_client::ChildShutdown::Ready(guard) => (Vec::new(), Some(guard)),
                    })
                })
                .await
                .unwrap_or_else(|_| (vec![tr!("quit.daemon_unknown")], None));
            cx.update(|cx| cx.global_mut::<Desktop>().exit.checking = false);
            let _ = this.update(cx, |this, cx| {
                this.install_checked_update(install, blockers, reservation, cx);
            });
        })
        .detach();
    }

    fn install_checked_update(
        &mut self,
        install: Option<Uuid>,
        blockers: Vec<String>,
        reservation: Option<launcher_client::ChildDrain>,
        cx: &mut Context<Self>,
    ) {
        if install.is_none() && self.updater_status != crate::updater::UpdateStatus::Available {
            return;
        }
        let allowed = !self.exit_plan(cx).pending() && blockers.is_empty();
        if !allowed {
            let mut message = tr!("daemon.service_busy");
            if !blockers.is_empty() {
                message.push_str(&format!(" ({})", blockers.join(", ")));
            }
            self.show_warning_toast(message);
            cx.notify();
        }
        let started = cx
            .try_global::<crate::updater::UpdaterState>()
            .and_then(|state| state.0.as_ref())
            .is_some_and(|updater| {
                #[cfg(target_os = "macos")]
                if let Some(id) = install {
                    return updater.finish_install(id, allowed) && allowed;
                }
                allowed && updater.install_available_update()
            });
        if started {
            cx.global_mut::<Desktop>().exit.child_drain = reservation;
            self.updater_status = crate::updater::UpdateStatus::Updating;
            self.reset_updater_button_animation();
            cx.notify();
        }
    }

    fn render_updater_button(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let status = self.updater_status;
        if status == crate::updater::UpdateStatus::Idle {
            return None;
        }

        let theme = Theme::current(cx);
        let foreground = theme.on_inverse;
        let available = status == crate::updater::UpdateStatus::Available;
        let button = div()
            .id("sidebar-update")
            .when(available, |button| {
                button
                    .role(gpui::Role::Button)
                    .aria_label(tr_cow!("updater.update"))
                    .track_focus(&self.updater_button_focus.clone().tab_stop(true))
            })
            .w(px(UPDATER_BUTTON_COLLAPSED_WIDTH))
            .h(px(20.0))
            .flex_none()
            .overflow_hidden()
            .rounded_full()
            .border_1()
            .border_color(gpui::transparent_black())
            .relative()
            .when(!available, |button| button.cursor_default())
            .bg(theme.accent)
            .text_color(foreground)
            .text_size(tokens::font::caption())
            .font_weight(FontWeight::SEMIBOLD)
            .when(available, |button| {
                button
                    .cursor_pointer()
                    .hover(|style| style.opacity(0.92))
                    .focus_visible(|style| style.border_color(theme.border_strong))
                    .active(|style| style.opacity(0.84))
                    .on_hover(cx.listener(|this, hovering: &bool, _, cx| {
                        this.set_updater_button_hovered(*hovering, cx);
                    }))
                    .on_activation(cx, |this, _, cx| this.start_available_update(cx))
            });

        if !available {
            let indicator = spinner(14.0, foreground);
            return Some(
                button
                    .role(gpui::Role::Status)
                    .aria_label(tr_cow!("updater.updating"))
                    .tooltip(Tooltip::text(tr!("updater.updating")))
                    .child(
                        div()
                            .size_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(indicator),
                    )
                    .into_any_element(),
            );
        }

        let label: SharedString = tr_cow!("updater.update").into();
        let animation_generation = self.updater_button_animation_generation;
        if animation_generation == 0 {
            return Some(
                button
                    .child(updater_button_available_content(foreground, label, 0.0))
                    .into_any_element(),
            );
        }

        let from_width = self.updater_button_animation_from_width;
        let from_reveal = self.updater_button_animation_from_reveal;
        let target_width = if self.updater_button_expanded() {
            UPDATER_BUTTON_EXPANDED_WIDTH
        } else {
            UPDATER_BUTTON_COLLAPSED_WIDTH
        };
        let target_reveal = if self.updater_button_expanded() {
            1.0
        } else {
            0.0
        };
        let current_width = self.updater_button_width.clone();
        let current_reveal = self.updater_button_label_reveal.clone();

        Some(
            button
                .with_animation(
                    SharedString::from(format!("sidebar-updater-expand-{animation_generation}")),
                    Animation::new(Duration::from_millis(150)).with_easing(ease_out_quint()),
                    move |button, delta| {
                        let width = from_width + (target_width - from_width) * delta;
                        let reveal = from_reveal + (target_reveal - from_reveal) * delta;
                        current_width.set(width);
                        current_reveal.set(reveal);
                        button.w(px(width)).child(updater_button_available_content(
                            foreground,
                            label.clone(),
                            reveal,
                        ))
                    },
                )
                .into_any_element(),
        )
    }

    pub(super) fn render_sidebar_footer(&self, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        div()
            .w_full()
            .flex()
            .items_center()
            .when(!self.is_settings_route(), |footer| {
                footer.child(
                    toolbar_icon_button("open-settings", "icons/settings.svg", theme)
                        .tab_index(0)
                        .tooltip(tr_cow!("common.settings"))
                        .on_activation(cx, |this, window, cx| {
                            this.open_settings_action(&OpenSettings, window, cx);
                        }),
                )
            })
            .child(div().flex_1())
            .when_some(self.render_updater_button(cx), |footer, button| {
                footer.child(button)
            })
    }

    /// Resolve every ordinary local project's branch in one background pass.
    /// The render path only computes an allocation-free source fingerprint;
    /// collection building and daemon requests happen once when that moves.
    fn ensure_sidebar_branch_labels(&self, cx: &mut Context<Self>) {
        if self.device.read().sidebar_grouping != SidebarGrouping::Project {
            return;
        }

        let mut fingerprint = 0xb4a7_c4e5_51de_ba11;
        for session in &self.server.state.sessions {
            if session.has_started() && matches!(&session.workspace, SessionWorkspace::Local) {
                fingerprint = mix_uuid(fingerprint, session.id);
                fingerprint = mix_uuid(fingerprint, session.project_id);
            }
        }
        for project in &self.server.state.projects {
            fingerprint = mix_uuid(fingerprint, project.id);
        }
        let Some(generation) = self.server.git.sidebar_branch_scan.begin(fingerprint) else {
            return;
        };

        let local_project_ids = self
            .server
            .state
            .sessions
            .iter()
            .filter(|session| {
                session.has_started() && matches!(&session.workspace, SessionWorkspace::Local)
            })
            .map(|session| session.project_id)
            .collect::<HashSet<_>>();
        let paths = self
            .server
            .state
            .projects
            .iter()
            .filter(|project| local_project_ids.contains(&project.id))
            .filter(|project| !project.is_projectless())
            .map(|project| project.path.clone())
            .collect::<HashSet<_>>();
        if paths.is_empty() {
            self.server.git.sidebar_branch_scan.finish(generation);
            self.server.git.sidebar_branch_labels.borrow_mut().clear();
            return;
        }

        let current = self.server.git.sidebar_branch_scan.generation.clone();
        let source = self.server.applied_connection();
        let workspace = launcher_client::WorkspaceClient::new(source.client.clone());
        cx.spawn(async move |launcher, cx| {
            let labels = cx
                .background_executor()
                .spawn(async move {
                    let mut labels = HashMap::new();
                    for path in paths {
                        if current.load(Ordering::Relaxed) != generation {
                            break;
                        }
                        let branch = match workspace.request(
                            launcher_client::WorkspaceOperation::InspectBranches {
                                cwd: path.clone(),
                                recursive: None,
                            },
                        ) {
                            Ok(launcher_client::WorkspaceResult::Branches {
                                snapshot: Some(snapshot),
                            }) => snapshot.display_branch().map(str::to_owned),
                            _ => None,
                        };
                        if let Some(branch) = branch {
                            labels.insert(path, branch);
                        }
                    }
                    labels
                })
                .await;
            let _ = launcher.update(cx, |launcher, cx| {
                if !launcher.server.accepts(&source) {
                    return;
                }
                if !launcher.server.git.sidebar_branch_scan.finish(generation) {
                    cx.notify();
                    return;
                }
                *launcher.server.git.sidebar_branch_labels.borrow_mut() = labels
                    .into_iter()
                    .map(|(path, branch)| (path, SharedString::from(branch)))
                    .collect();
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn cache_sidebar_branch_label(&self, path: &Path, branch: Option<&str>) {
        let mut labels = self.server.git.sidebar_branch_labels.borrow_mut();
        if let Some(branch) = branch.filter(|branch| !branch.is_empty()) {
            labels.insert(path.to_path_buf(), SharedString::from(branch.to_owned()));
        } else {
            labels.remove(path);
        }
    }

    pub(super) fn render_sidebar_header(&self, cx: &mut Context<Self>) -> Div {
        sidebar_ui::nav_list()
            .child(self.render_sidebar_new_session(cx))
            .children(
                DASHBOARD_LINKS
                    .into_iter()
                    .map(|link| self.render_dashboard_link(link, cx)),
            )
    }

    pub(super) fn render_sidebar_body(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        self.ensure_sidebar_branch_labels(cx);

        let snapshot = self.sidebar_rows_cached(Local::now().date_naive(), unix_time());
        // Restored selection exists before ListState knows the viewport size.
        // Retry after the first layout so nearest-edge alignment has a height.
        if self.sidebar_list_state.viewport_bounds().size.height <= Pixels::ZERO
            && let Some(session_id) = self
                .pending_session_activation
                .map(|pending| pending.session_id)
                .or(self.server.state.selected_session)
        {
            let entity = cx.entity().downgrade();
            window.on_next_frame(move |_, cx| {
                let _ = entity.update(cx, |this, cx| {
                    let selected_session = this
                        .pending_session_activation
                        .map(|pending| pending.session_id)
                        .or(this.server.state.selected_session);
                    if selected_session == Some(session_id) {
                        this.reveal_sidebar_session(session_id);
                        cx.notify();
                    }
                });
            });
        }
        let history_scrolled =
            self.sidebar_list_state.scroll_px_offset_for_scrollbar().y < px(-0.5);
        let entity = cx.entity().downgrade();

        let history = sidebar_ui::scroll_body(
            "sidebar-scroll",
            history_scrolled,
            div()
                .px(px(sidebar_ui::PADDING_X))
                .size_full()
                .child(
                    list(
                        self.sidebar_list_state.clone(),
                        move |index, _window, cx| {
                            entity
                                .upgrade()
                                .map(|entity| {
                                    entity.update(cx, |this, cx| {
                                        this.sidebar_row(index, &snapshot, cx)
                                    })
                                })
                                .unwrap_or_else(|| div().into_any_element())
                        },
                    )
                    .size_full(),
                )
                .child(crate::ui::list_hints::keep_item_height_hints(
                    &self.sidebar_list_state,
                    px(SIDEBAR_SESSION_ROW_HEIGHT),
                )),
            scrollbar::vertical(&self.sidebar_list_state, &self.sidebar_scrollbar),
            &theme,
        );

        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .when(
                self.device.read().sidebar_grouping == SidebarGrouping::Project,
                |body| body.child(self.render_sidebar_history_label(cx)),
            )
            .child(history)
    }

    /// Keep a newly selected task visible without disturbing the sidebar when
    /// its row is already fully inside the viewport.
    pub(super) fn reveal_sidebar_session(&self, session_id: Uuid) {
        let snapshot = self.sidebar_rows_cached(Local::now().date_naive(), unix_time());
        if let Some(index) = sidebar_session_row_index(&snapshot.rows, session_id) {
            reveal_sidebar_list_row(&self.sidebar_list_state, &snapshot.rows, index);
        }
    }

    /// The sidebar row snapshot, rebuilt only when its inputs move.
    ///
    /// The sidebar re-renders at pulse cadence whenever one of its session
    /// rows shows a working spinner, and rebuilding the snapshot sorts every
    /// started session and runs calendar math per session — far too much per
    /// tick for values that move at most once per stream commit. The
    /// fingerprint is an allocation-free scan of exactly what
    /// [`Self::sidebar_rows`] reads: started sessions with their project and
    /// recency, the presentation preferences, the collapsed-group set, and
    /// today's date and the moving project-recency boundary.
    fn sidebar_rows_cached(&self, today: NaiveDate, now: u64) -> Rc<SidebarSnapshot> {
        let mut fingerprint = mix(0x51de_ba5e_5eed_c0de, today.num_days_from_ce() as u64);
        fingerprint = mix(
            fingerprint,
            match self.device.read().sidebar_grouping {
                SidebarGrouping::Project => 1,
                SidebarGrouping::Updated => 2,
            },
        );
        fingerprint = mix(
            fingerprint,
            match self.device.read().sidebar_ordering {
                SidebarOrdering::Newest => 1,
                SidebarOrdering::Oldest => 2,
            },
        );
        fingerprint = sidebar_index_fingerprint(
            fingerprint,
            &self.server.state.sessions,
            &self.server.state.projects,
            self.device.read().sidebar_grouping,
            now,
        );
        if self.device.read().sidebar_grouping == SidebarGrouping::Project {
            // A map has no stable iteration order; combine order-independently.
            let revealed =
                self.sidebar_project_reveal_counts
                    .iter()
                    .fold(0u64, |combined, (group, count)| {
                        combined.wrapping_add(group.mix_fingerprint(*count as u64))
                    });
            fingerprint = mix(
                mix(fingerprint, self.sidebar_project_reveal_counts.len() as u64),
                revealed,
            );
        }
        // A set has no stable iteration order; combine order-independently.
        let collapsed = self
            .sidebar_collapsed_groups
            .iter()
            .fold(0u64, |combined, group| {
                combined.wrapping_add(group.mix_fingerprint(0))
            });
        fingerprint = mix(
            mix(fingerprint, self.sidebar_collapsed_groups.len() as u64),
            collapsed,
        );
        if self.sidebar_rows_fingerprint.get() != Some(fingerprint) {
            let snapshot = self.sidebar_rows(today, now);
            self.sync_sidebar_rows(&self.sidebar_rows_snapshot.borrow().rows, &snapshot.rows);
            *self.sidebar_rows_snapshot.borrow_mut() = Rc::new(snapshot);
            self.sidebar_rows_fingerprint.set(Some(fingerprint));
        }
        self.sidebar_rows_snapshot.borrow().clone()
    }

    /// Snapshot the session history as a flat list of lightweight rows under
    /// the current grouping and ordering preferences.
    fn sidebar_rows(&self, today: NaiveDate, now: u64) -> SidebarSnapshot {
        let mut snapshot =
            SidebarSnapshot::indexed(&self.server.state.sessions, &self.server.state.projects);
        let mut sorted_sessions = self
            .server
            .state
            .sessions
            .iter()
            .filter(|session| session.has_started())
            .collect::<Vec<_>>();
        sort_sidebar_sessions(&mut sorted_sessions, self.device.read().sidebar_ordering);

        let mut rows = Vec::new();
        match self.device.read().sidebar_grouping {
            SidebarGrouping::Updated => {
                let mut grouped_sessions: [Vec<Uuid>; 6] = std::array::from_fn(|_| Vec::new());
                for session in sorted_sessions {
                    grouped_sessions
                        [session_date_group(sidebar_session_timestamp(session), today).index()]
                    .push(session.id);
                }
                let mut groups = SessionDateGroup::ALL;
                if self.device.read().sidebar_ordering == SidebarOrdering::Oldest {
                    groups.reverse();
                }
                for date_group in groups {
                    let group = SidebarGroup::Updated(date_group);
                    let sessions = &mut grouped_sessions[date_group.index()];
                    let collapsed = self.sidebar_collapsed_groups.contains(&group);
                    append_sidebar_group_rows(&mut rows, group, sessions, collapsed, false);
                    if collapsed && !sessions.is_empty() {
                        snapshot
                            .collapsed_members
                            .insert(group, std::mem::take(sessions));
                    }
                }
                // Keep the actions available even without a first date group.
                if rows.is_empty() {
                    rows.push(SidebarRow::Header(SidebarGroup::Updated(
                        SessionDateGroup::Today,
                    )));
                }
            }
            SidebarGrouping::Project => {
                let recent_cutoff = now.saturating_sub(SIDEBAR_PROJECT_RECENT_WINDOW_SECONDS);
                let session_timestamps = sorted_sessions
                    .iter()
                    .map(|session| (session.id, sidebar_session_timestamp(session)))
                    .collect::<HashMap<_, _>>();
                let projectless_project_ids = self
                    .server
                    .state
                    .projects
                    .iter()
                    .filter(|project| project.is_projectless())
                    .map(|project| project.id)
                    .collect::<HashSet<_>>();
                for (group, sessions) in
                    project_sidebar_groups(&sorted_sessions, &projectless_project_ids)
                {
                    // Include history hidden behind Show More in the badge.
                    if self.sidebar_collapsed_groups.contains(&group) {
                        append_sidebar_group_rows(&mut rows, group, &sessions, true, false);
                        snapshot.collapsed_members.insert(group, sessions);
                        continue;
                    }
                    let revealed_older_sessions = self
                        .sidebar_project_reveal_counts
                        .get(&group)
                        .copied()
                        .unwrap_or_default();
                    let (visible_sessions, show_more) = visible_project_sessions(
                        &sessions,
                        &session_timestamps,
                        recent_cutoff,
                        revealed_older_sessions,
                    );
                    append_sidebar_group_rows(
                        &mut rows,
                        group,
                        &visible_sessions,
                        false,
                        show_more,
                    );
                }
            }
        }
        snapshot.rows = rows;
        snapshot
    }

    /// Keep the virtualized list in sync with the current row snapshot.
    /// Rows are cheap values, so only the minimal changed suffix is spliced,
    /// preserving scroll position and measured heights across unrelated churn
    /// (e.g. the active session's `updated_at` bumping on every stream tick).
    fn sync_sidebar_rows(&self, cached: &[SidebarRow], rows: &[SidebarRow]) {
        let prefix = cached
            .iter()
            .zip(rows.iter())
            .take_while(|(a, b)| a == b)
            .count();
        let old_count = cached.len();
        if prefix == old_count && prefix == rows.len() {
            return;
        }
        if old_count == 0 {
            self.sidebar_list_state
                .reset_with_uniform_height(rows.len(), px(SIDEBAR_SESSION_ROW_HEIGHT));
        } else {
            self.sidebar_list_state
                .splice(prefix..old_count, rows.len() - prefix);
            // Newly inserted rows have no measured height yet; give them the
            // uniform hint so the scrollbar keeps a correct total height.
            self.sidebar_list_state
                .clone()
                .with_uniform_item_height(px(SIDEBAR_SESSION_ROW_HEIGHT));
        }
    }

    fn sidebar_row(
        &self,
        index: usize,
        snapshot: &SidebarSnapshot,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let rows = &snapshot.rows;
        let Some(row) = rows.get(index) else {
            return div().into_any_element();
        };
        match *row {
            SidebarRow::Header(group) => {
                let has_expanded_children = rows.get(index + 1).is_some_and(|row| {
                    matches!(row, SidebarRow::Session(_) | SidebarRow::ShowMore(_))
                });
                // The first date header sits at row 0; project grouping hosts
                // the same actions on the history label.
                let show_header_actions =
                    self.device.read().sidebar_grouping == SidebarGrouping::Updated && index == 0;
                self.render_sidebar_group_header(
                    snapshot,
                    group,
                    show_header_actions,
                    has_expanded_children,
                    cx,
                )
                .into_any_element()
            }
            SidebarRow::Session(session_id) => self
                .render_sidebar_session_item(snapshot, session_id, cx)
                .into_any_element(),
            SidebarRow::ShowMore(group) => {
                self.render_sidebar_show_more(group, cx).into_any_element()
            }
            SidebarRow::GroupSpacer => div()
                .w_full()
                .h(px(SIDEBAR_GROUP_SPACER_HEIGHT))
                .into_any_element(),
        }
    }

    fn collapsed_group_attention(
        &self,
        snapshot: &SidebarSnapshot,
        group: SidebarGroup,
    ) -> Option<CollapsedGroupAttention> {
        let mut attention = None;
        for &id in snapshot.collapsed_members.get(&group)? {
            let Some(session) = snapshot.session(&self.server.state.sessions, id) else {
                continue;
            };
            let selected = self.active_page.is_none()
                && sidebar_session_selected(
                    self.server.state.selected_session,
                    self.pending_session_activation
                        .map(|pending| pending.session_id),
                    session.id,
                );
            let unread = !selected && self.is_session_unread(session.id);
            if let Some(next) = session_attention_indicator(session.status, unread) {
                attention = CollapsedGroupAttention::merge(attention, next);
                if attention == Some(CollapsedGroupAttention::Failed) {
                    break;
                }
            }
        }
        attention
    }

    fn render_sidebar_group_header(
        &self,
        snapshot: &SidebarSnapshot,
        group: SidebarGroup,
        show_header_actions: bool,
        has_expanded_children: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current(cx);
        let collapsed = self.sidebar_collapsed_groups.contains(&group);
        let group_key = group.element_key();
        let group_name = SharedString::from(format!("sidebar-group-header-{group_key}"));
        let header_focus = self
            .sidebar_group_header_focuses
            .borrow_mut()
            .entry(group)
            .or_insert_with(|| cx.focus_handle().tab_stop(true))
            .clone();
        let show_folder_icon =
            matches!(group, SidebarGroup::Project(_) | SidebarGroup::Projectless);
        let folder_icon = if collapsed {
            "icons/folder.svg"
        } else {
            "icons/folder-open.svg"
        };
        let label = match group {
            SidebarGroup::Updated(group) => group.label(),
            SidebarGroup::Project(project_id) => snapshot
                .project(&self.server.state.projects, project_id)
                .map(Project::display_name)
                .unwrap_or_else(|| tr!("project.no_project_name")),
            SidebarGroup::Projectless => tr!("project.no_project_name"),
        };
        let updated_chevron = matches!(group, SidebarGroup::Updated(_)).then(|| {
            icon("icons/chevron-down.svg", 14.0, theme.text_secondary)
                .when(collapsed, |icon| {
                    icon.with_transformation(gpui::Transformation::rotate(gpui::percentage(0.75)))
                })
                .invisible()
                .group_hover(group_name.clone(), |icon| icon.visible())
        });
        let compose = show_folder_icon.then(|| {
            let compose_focus = self
                .sidebar_group_compose_focuses
                .borrow_mut()
                .entry(group)
                .or_insert_with(|| cx.focus_handle().tab_stop(true))
                .clone();
            div()
                .w(px(20.0))
                .h(px(22.0))
                .flex_none()
                .flex()
                .items_center()
                .justify_end()
                .child(
                    div()
                        .id(SharedString::from(format!(
                            "sidebar-group-compose-{group_key}"
                        )))
                        .role(gpui::Role::Button)
                        .aria_label(tr_cow!("menu.new_task"))
                        .track_focus(&compose_focus)
                        .w_0()
                        .h(px(22.0))
                        .overflow_hidden()
                        .rounded(tokens::radius::xs())
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .opacity(0.0)
                        .group_hover(group_name.clone(), |style| style.w(px(20.0)).opacity(1.0))
                        .focus_visible(|style| {
                            style
                                .w(px(20.0))
                                .opacity(1.0)
                                .border_1()
                                .border_color(theme.accent)
                        })
                        .hover(|style| style.bg(theme.overlay))
                        .active(|style| style.bg(theme.overlay_strong))
                        .tooltip(Tooltip::text(tr!("menu.new_task")))
                        .child(icon("icons/compose.svg", 14.0, theme.text_secondary))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_activation(cx, move |this, window, cx| {
                            this.open_new_task_for_sidebar_group(group, window, cx);
                        }),
                )
        });

        let collapsed_indicator = collapsed
            .then(|| self.collapsed_group_attention(snapshot, group))
            .flatten()
            .map(|attention| match attention {
                CollapsedGroupAttention::Failed => div()
                    .size(px(12.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(div().size(px(6.0)).rounded_full().bg(theme.danger))
                    .into_any_element(),
                CollapsedGroupAttention::Waiting => div()
                    .size(px(12.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(div().size(px(6.0)).rounded_full().bg(theme.warning))
                    .into_any_element(),
                CollapsedGroupAttention::Unread => breathing_unread_dot(theme.accent),
            });

        let header = session_group_header(&theme)
            .id(SharedString::from(format!(
                "sidebar-group-toggle-{group_key}"
            )))
            .role(gpui::Role::Button)
            .aria_label(label.clone())
            .aria_expanded(!collapsed)
            .track_focus(&header_focus)
            .tab_group()
            .group(group_name)
            .relative()
            .w_full()
            .rounded(tokens::radius::sm())
            .border_1()
            .border_color(gpui::transparent_black())
            .cursor_pointer()
            .when(show_folder_icon, |el| {
                el.text_size(tokens::font::body())
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.text_secondary)
            })
            .focus_visible(|style| style.border_color(theme.accent))
            .hover(|style| style.bg(theme.sidebar_item_hover))
            .active(|style| style.bg(theme.sidebar_item_active))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h(px(22.0))
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .when(show_folder_icon, |element| {
                        element.child(icon(folder_icon, 14.0, theme.text_secondary))
                    })
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(2.0))
                            .child(div().min_w_0().truncate().child(label))
                            .when_some(updated_chevron, |element, chevron| element.child(chevron)),
                    )
                    .child(div().flex_1()),
            )
            .when_some(collapsed_indicator, |element, indicator| {
                element.child(indicator)
            })
            .when_some(compose, |element, compose| element.child(compose))
            .when(show_header_actions, |element| {
                element.child(self.render_sidebar_header_actions(cx))
            })
            .on_activation(cx, move |this, _, cx| this.toggle_sidebar_group(group, cx))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                if !header_focus.is_focused(window) || event.keystroke.modifiers.modified() {
                    return;
                }
                match event.keystroke.key.as_str() {
                    "left" if !collapsed => {
                        this.set_sidebar_group_collapsed(group, true, cx);
                        cx.stop_propagation();
                    }
                    "right" if collapsed => {
                        this.set_sidebar_group_collapsed(group, false, cx);
                        cx.stop_propagation();
                    }
                    _ => {}
                }
            }));

        div()
            .relative()
            .w_full()
            .pb(px(SIDEBAR_GROUP_HEADER_BOTTOM_GAP))
            .child(header)
            .when(show_folder_icon && has_expanded_children, |element| {
                // Anchor on the borderless row wrapper — matching session and
                // show-more rows — so the header's 1px focus border never
                // offsets the guide horizontally or leaves a 1px vertical seam.
                element.child(
                    div()
                        .absolute()
                        .left(px(SIDEBAR_GROUP_GUIDE_X))
                        .top(px(21.0))
                        .bottom_0()
                        .w(px(1.0))
                        .bg(theme.border),
                )
            })
    }

    fn open_new_task_for_sidebar_group(
        &mut self,
        group: SidebarGroup,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active_page = None;
        match group {
            SidebarGroup::Project(project_id) => self.select_project(project_id, cx),
            SidebarGroup::Projectless => self.create_projectless_session(cx),
            SidebarGroup::Updated(_) => return,
        }
        let focus = self.composer_focus(cx);
        window.focus(&focus, cx);
    }

    fn render_sidebar_show_more(&self, group: SidebarGroup, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        let focus = self
            .sidebar_show_more_focuses
            .borrow_mut()
            .entry(group)
            .or_insert_with(|| cx.focus_handle())
            .clone();
        let button = sidebar_show_more_button(group, &focus, &theme, cx)
            .on_activation(cx, move |this, _, cx| {
                this.show_more_project_sessions(group, cx)
            });

        div()
            .relative()
            .w_full()
            .h(px(SIDEBAR_SHOW_MORE_ROW_HEIGHT))
            .pl(px(SIDEBAR_GROUP_CHILD_PADDING))
            .flex()
            .items_center()
            .child(button)
            .child(
                div()
                    .absolute()
                    .left(px(SIDEBAR_GROUP_GUIDE_X))
                    .top_0()
                    .w(px(SIDEBAR_GROUP_CHILD_PADDING
                        - SIDEBAR_GROUP_GUIDE_X
                        - 4.0))
                    .h(px(15.0))
                    .border_l_1()
                    .border_b_1()
                    .rounded_bl(tokens::radius::xs())
                    .border_color(theme.border),
            )
    }

    fn show_more_project_sessions(&mut self, group: SidebarGroup, cx: &mut Context<Self>) {
        let revealed = self.sidebar_project_reveal_counts.entry(group).or_default();
        *revealed = revealed.saturating_add(SIDEBAR_PROJECT_REVEAL_BATCH);
        self.sidebar_rows_fingerprint.set(None);
        cx.notify();
    }

    fn toggle_sidebar_group(&mut self, group: SidebarGroup, cx: &mut Context<Self>) {
        let collapsed = !self.sidebar_collapsed_groups.contains(&group);
        self.set_sidebar_group_collapsed(group, collapsed, cx);
    }

    pub(super) fn collapse_all_sidebar_groups(&mut self, cx: &mut Context<Self>) {
        let groups = self
            .sidebar_rows_cached(Local::now().date_naive(), unix_time())
            .rows
            .iter()
            .filter_map(|row| match row {
                SidebarRow::Header(group) => Some(*group),
                _ => None,
            })
            .collect::<Vec<_>>();
        let mut changed = false;
        for group in groups {
            changed |= self.sidebar_collapsed_groups.insert(group);
            changed |= self.sidebar_project_reveal_counts.remove(&group).is_some();
        }
        if changed {
            self.sidebar_rows_fingerprint.set(None);
            cx.notify();
        }
    }

    fn set_sidebar_group_collapsed(
        &mut self,
        group: SidebarGroup,
        collapsed: bool,
        cx: &mut Context<Self>,
    ) {
        let collapse_changed = if collapsed {
            self.sidebar_collapsed_groups.insert(group)
        } else {
            self.sidebar_collapsed_groups.remove(&group)
        };
        let reveal_reset = collapsed && self.sidebar_project_reveal_counts.remove(&group).is_some();
        if collapse_changed || reveal_reset {
            self.sidebar_rows_fingerprint.set(None);
            cx.notify();
        }
    }

    fn set_sidebar_grouping(&mut self, grouping: SidebarGrouping, cx: &mut Context<Self>) {
        if self.device.read().sidebar_grouping == grouping {
            return;
        }
        self.device.edit().sidebar_grouping = grouping;
        self.sidebar_rows_fingerprint.set(None);
        self.server.git.sidebar_branch_scan.invalidate();
        self.sidebar_list_state.scroll_to(ListOffset {
            item_ix: 0,
            offset_in_item: Pixels::ZERO,
        });
        self.save_device_preferences();
        Desktop::broadcast_device_change(self.server.key(), registry::DeviceChange::Sidebar, cx);
        cx.notify();
    }

    fn set_sidebar_ordering(&mut self, ordering: SidebarOrdering, cx: &mut Context<Self>) {
        if self.device.read().sidebar_ordering == ordering {
            return;
        }
        self.device.edit().sidebar_ordering = ordering;
        self.sidebar_rows_fingerprint.set(None);
        self.sidebar_list_state.scroll_to(ListOffset {
            item_ix: 0,
            offset_in_item: Pixels::ZERO,
        });
        self.save_device_preferences();
        Desktop::broadcast_device_change(self.server.key(), registry::DeviceChange::Sidebar, cx);
        cx.notify();
    }

    fn begin_session_rename(
        &mut self,
        session_id: Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(title) = self
            .server
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .map(localized_session_title)
        else {
            return;
        };

        self.session_rename = Some(session_id);
        self.session_rename_input.update(cx, |input, cx| {
            input.set_content(title, cx);
            input.select_all_text(cx);
        });
        let focus = self.session_rename_input.read(cx).focus();
        window.on_next_frame(move |window, cx| window.focus(&focus, cx));
        cx.notify();
    }

    pub(super) fn commit_session_rename(&mut self, cx: &mut Context<Self>) {
        let Some(session_id) = self.session_rename.take() else {
            return;
        };
        let title = self
            .session_rename_input
            .read(cx)
            .content()
            .trim()
            .to_owned();
        if !title.is_empty() {
            let _ = self.rename_session(session_id, &title);
        }
        cx.notify();
    }

    fn cancel_session_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.session_rename.take().is_none() {
            return;
        }
        let focus = self.composer_focus(cx);
        window.focus(&focus, cx);
        cx.notify();
    }

    fn render_sidebar_session_item(
        &self,
        snapshot: &SidebarSnapshot,
        session_id: Uuid,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::current(cx);
        let Some(session) = snapshot.session(&self.server.state.sessions, session_id) else {
            return div().into_any_element();
        };
        let selected = self.active_page.is_none()
            && sidebar_session_selected(
                self.server.state.selected_session,
                self.pending_session_activation
                    .map(|pending| pending.session_id),
                session_id,
            );
        let working = matches!(
            session.status,
            SessionStatus::Connecting | SessionStatus::Working
        );
        let unread = session.status == SessionStatus::Idle
            && !selected
            && self.is_session_unread(session_id);
        let project = snapshot.project(&self.server.state.projects, session.project_id);
        let grouped_by_project = self.device.read().sidebar_grouping == SidebarGrouping::Project;
        let left_padding = if grouped_by_project {
            SIDEBAR_GROUP_CHILD_PADDING
        } else {
            8.0
        };
        let detail_label = if grouped_by_project {
            persisted_sidebar_branch_label(&session.workspace)
                .map(|branch| SharedString::from(branch.to_owned()))
                .or_else(|| {
                    if !matches!(&session.workspace, SessionWorkspace::Local) {
                        return None;
                    }
                    project.and_then(|project| {
                        self.server
                            .git
                            .sidebar_branch_labels
                            .borrow()
                            .get(&project.path)
                            .cloned()
                    })
                })
        } else {
            Some(SharedString::from(
                project
                    .map(Project::display_name)
                    .unwrap_or_else(|| tr!("sidebar.unknown_project")),
            ))
        };
        let has_detail_label = detail_label.is_some();
        let detail_icon = if grouped_by_project {
            "icons/git-branch.svg"
        } else {
            "icons/folder.svg"
        };
        let rename_input =
            (self.session_rename == Some(session_id)).then(|| self.session_rename_input.clone());
        let renaming = rename_input.is_some();
        let session_label = SharedString::from(localized_session_title(session));
        let title = if let Some(rename_input) = rename_input {
            div()
                .id(SharedString::from(format!(
                    "session-rename-field-{session_id}"
                )))
                .key_context(SESSION_RENAME_PARENT_CONTEXT)
                .on_action(cx.listener(|this, _: &CancelSessionRename, window, cx| {
                    this.cancel_session_rename(window, cx);
                }))
                .h(px(18.0))
                .flex_1()
                .min_w_0()
                .px(px(4.0))
                .rounded(tokens::radius::xs())
                .border_1()
                .border_color(theme.accent)
                .bg(theme.inset)
                .flex()
                .items_center()
                .text_size(tokens::font::body())
                .text_color(theme.text)
                .child(rename_input)
                .into_any_element()
        } else {
            div()
                .flex_1()
                .min_w_0()
                .whitespace_normal()
                .line_clamp(1)
                .text_overflow(gpui::TextOverflow::Truncate("...".into()))
                .text_size(tokens::font::body())
                .when(selected || unread, |el| el.font_weight(FontWeight::MEDIUM))
                .text_color(theme.text)
                .child(session_label.clone())
                .into_any_element()
        };
        let launcher = cx.entity().downgrade();
        let menu = self.menu_handle(format!("session-{session_id}"), cx);
        let row_focus = menu.trigger_focus().clone();
        let keyboard_menu = menu.clone();
        let row = div()
            .id(SharedString::from(format!("session-{}", session.id)))
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(3.0))
            .pl(px(left_padding))
            .pr(tokens::space::sm())
            .py(px(7.0))
            .rounded(tokens::radius::sm())
            .border_1()
            .border_color(gpui::transparent_black())
            .cursor_pointer()
            .when(selected, |element| {
                element.bg(theme.sidebar_item_background)
            })
            .when(!selected, |element| {
                element.hover(|element| element.bg(theme.sidebar_item_hover))
            })
            .active(|element| element.bg(theme.sidebar_item_active))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .overflow_hidden()
                    .line_height(tokens::font::body_line())
                    .child(title)
                    .when(working, |element| {
                        element.child(motion::spin_task(icon(
                            "icons/loader-circle.svg",
                            12.0,
                            status_color(&theme, session.status),
                        )))
                    })
                    .when(session.status == SessionStatus::Background, |element| {
                        element.child(icon(
                            "icons/hourglass.svg",
                            12.0,
                            status_color(&theme, session.status),
                        ))
                    })
                    .when(session.status == SessionStatus::Waiting, |element| {
                        element.child(icon(
                            "icons/alert.svg",
                            12.0,
                            status_color(&theme, session.status),
                        ))
                    })
                    .when(session.status == SessionStatus::Failed, |element| {
                        element.child(icon(
                            "icons/x.svg",
                            12.0,
                            status_color(&theme, session.status),
                        ))
                    })
                    .when(unread, |element| {
                        element.child(breathing_unread_dot(theme.accent))
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .text_size(tokens::font::subhead())
                    .line_height(tokens::font::subhead_line())
                    .when_some(detail_label, |element, label| {
                        element
                            .child(icon(
                                detail_icon,
                                tokens::size::ICON_XS,
                                theme.text_tertiary,
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(theme.text_tertiary)
                                    .child(label),
                            )
                    })
                    .when(!has_detail_label, |element| element.child(div().flex_1()))
                    .when_some(
                        session_time_label(session, unix_time()),
                        |element, label| {
                            element.child(
                                div()
                                    .flex_none()
                                    .text_size(tokens::font::caption())
                                    .text_color(if session.is_busy() {
                                        theme.text_secondary
                                    } else {
                                        theme.text_tertiary
                                    })
                                    .child(SharedString::from(label)),
                            )
                        },
                    ),
            )
            .when(!renaming, |element| {
                element
                    .role(gpui::Role::Button)
                    .aria_label(session_label)
                    .aria_selected(selected)
                    .track_focus(&row_focus)
                    .focus_visible(|style| style.border_color(theme.accent))
                    .on_key_down(cx.listener(move |_, event: &KeyDownEvent, window, cx| {
                        if event.keystroke.key == "f10" && event.keystroke.modifiers.shift {
                            keyboard_menu.open_context_menu(window, cx);
                            cx.stop_propagation();
                        }
                    }))
                    .on_activation(cx, move |this, _, cx| this.select_session(session_id, cx))
            });
        let row = if renaming {
            div()
                .w_full()
                .child(row)
                .on_mouse_down_out(cx.listener(move |this, _, _, cx| {
                    if this.session_rename == Some(session_id) {
                        this.commit_session_rename(cx);
                    }
                }))
                .into_any_element()
        } else {
            context_menu(
                div().w_full().child(row),
                SharedString::from(format!("session-menu-{session_id}")),
                &menu,
                move |_| {
                    let rename_launcher = launcher.clone();
                    let remove_launcher = launcher.clone();
                    vec![
                        MenuItem::new(tr!("common.rename"), move |window, cx| {
                            let _ = rename_launcher.update(cx, |launcher, cx| {
                                launcher.begin_session_rename(session_id, window, cx);
                            });
                        }),
                        MenuItem::Separator,
                        MenuItem::new(tr!("common.remove"), move |_, cx| {
                            let _ = remove_launcher
                                .update(cx, |launcher, cx| launcher.remove_session(session_id, cx));
                        }),
                    ]
                },
            )
        };

        div()
            .relative()
            .w_full()
            .pb(px(SIDEBAR_SESSION_ROW_GAP))
            .child(row)
            .when(grouped_by_project, |element| {
                element.child(
                    div()
                        .absolute()
                        .left(px(SIDEBAR_GROUP_GUIDE_X))
                        .top_0()
                        .bottom_0()
                        .w(px(1.0))
                        .bg(theme.border),
                )
            })
            .into_any_element()
    }

    // ── Empty states ───────────────────────────────────────────────────────

    pub(super) fn render_empty_state(
        &self,
        width: f32,
        repositories: Option<AnyElement>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current(cx);
        let Some(project) = self.selected_project() else {
            return div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .px_8()
                .pb(px(46.0))
                .child(icon("icons/sparkle.svg", 24.0, theme.accent))
                .child(
                    div()
                        .mt(tokens::space::lg())
                        .text_size(tokens::font::page_title())
                        .line_height(tokens::font::page_title_line())
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child(tr_cow!("onboarding.open_project_to_begin")),
                )
                .child(
                    div()
                        .mt(tokens::space::sm())
                        .max_w(px(380.0))
                        .text_center()
                        .text_size(tokens::font::body())
                        .line_height(tokens::font::body_line())
                        .text_color(theme.text_secondary)
                        .child(tr_cow!("onboarding.description")),
                )
                .child(
                    div()
                        .mt(tokens::space::xl())
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(tokens::space::sm())
                        .tab_index(0)
                        .tab_group()
                        .tab_stop(false)
                        .child(
                            button(
                                "onboarding-add-project",
                                ButtonVariant::Primary,
                                ButtonSize::Md,
                                false,
                                &theme,
                            )
                            .track_focus(&self.onboarding_add_project_focus)
                            .h(tokens::size::control_lg())
                            .px(tokens::space::lg())
                            .rounded(px(9999.0))
                            .label(tr_cow!("onboarding.open_project_folder"))
                            .on_activation(cx, |this, _, cx| this.add_project(cx)),
                        )
                        .child(
                            button(
                                "onboarding-projectless",
                                ButtonVariant::Ghost,
                                ButtonSize::Md,
                                false,
                                &theme,
                            )
                            .track_focus(&self.onboarding_projectless_focus)
                            .tab_index(1)
                            .px(tokens::space::md())
                            .rounded(px(9999.0))
                            .text_color(theme.text_secondary)
                            .child(icon(
                                "icons/x.svg",
                                tokens::size::ICON_XS,
                                theme.text_tertiary,
                            ))
                            .accessibility_label(tr_cow!("project.no_project"))
                            .child(tr_cow!("project.no_project"))
                            .on_activation(cx, |this, _, cx| this.create_projectless_session(cx)),
                        ),
                );
        };

        let headline = div()
            .mt(px(14.0))
            .min_h(sp(tokens::size::CONTROL_LG))
            .w_full()
            .flex()
            .items_center()
            .justify_center()
            .text_size(tokens::font::page_title())
            .line_height(tokens::font::page_title_line())
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.text);
        let headline = if project.is_projectless() {
            headline.child(tr_cow!("onboarding.what_should_we_build"))
        } else {
            let site = ProjectPickerSite::EmptyState;
            let handle = self.project_picker_handle(site, cx);
            let clear = icon_button("clear-empty-state-project", "icons/x.svg", theme)
                .track_focus(&self.onboarding_projectless_focus)
                .tooltip(tr!("project.no_project"))
                .on_activation(cx, |this, window, cx| {
                    window.focus(&this.composer_focus(cx), cx);
                    this.create_projectless_session_from_composer(cx);
                });
            let pill = crate::ui::project_pill(
                project.name.clone().into(),
                &handle,
                &theme,
                clear,
                |trigger| self.render_project_picker(trigger, &handle, site, cx),
            );
            // Keep the complete localized question together when the two
            // side panels or a larger UI font leave little room for a name.
            if px(width) < sp(380.0).to_pixels(window.rem_size()) {
                headline
                    .flex_col()
                    .gap(tokens::space::sm())
                    .child(tr_cow!("onboarding.what_should_we_build"))
                    .child(pill)
            } else {
                headline
                    .child(
                        div()
                            .flex_none()
                            .child(tr_cow!("onboarding.what_should_we_build_in")),
                    )
                    .child(pill)
                    .child(div().flex_none().child(tr_cow!("onboarding.question_mark")))
            }
        };

        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .relative()
            .child(
                div()
                    .id("empty-state-scroll")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.empty_state_scroll)
                    .child(
                        div()
                            .w_full()
                            .min_h_full()
                            .flex()
                            .flex_col()
                            .items_center()
                            .justify_center()
                            .px(tokens::space::xl())
                            .pt(px(28.0))
                            .pb(px(36.0))
                            .child(icon("icons/sparkle.svg", 20.0, theme.accent))
                            .child(headline)
                            .children(repositories),
                    ),
            )
            .child(scrollbar::vertical(
                &self.empty_state_scroll,
                &self.empty_state_scrollbar,
            ))
    }
}

pub(super) fn localized_session_title(session: &AgentSession) -> String {
    let title = session.display_title();
    if title == AgentSession::DEFAULT_TITLE {
        tr!("session.new_task")
    } else {
        title.to_owned()
    }
}

fn sidebar_session_selected(
    selected_session: Option<Uuid>,
    pending_session: Option<Uuid>,
    session_id: Uuid,
) -> bool {
    pending_session.map_or(selected_session == Some(session_id), |pending| {
        pending == session_id
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn sidebar_show_more_renders_and_activates_once(cx: &mut gpui::TestAppContext) {
        struct History {
            focus: FocusHandle,
            clicks: usize,
        }
        impl Render for History {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                sidebar_show_more_button(
                    SidebarGroup::Projectless,
                    &self.focus,
                    &Theme::current(cx),
                    cx,
                )
                .debug_selector(|| "show-more".into())
                .on_activation(cx, |this, _, _| this.clicks += 1)
            }
        }
        cx.update(gpui_component::init);
        let (view, cx) = cx.add_window_view(|_, cx| History {
            focus: cx.focus_handle(),
            clicks: 0,
        });
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            window.focus(&view.read(cx).focus.clone(), cx);
            window.draw(cx).clear(cx);
        });
        cx.simulate_keystrokes("space");
        cx.simulate_event(gpui::KeyUpEvent {
            keystroke: gpui::Keystroke::parse("space").unwrap(),
        });
        view.read_with(cx, |view, _| assert_eq!(view.clicks, 1));
        let bounds = cx.debug_bounds("show-more").unwrap();
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        view.read_with(cx, |view, _| assert_eq!(view.clicks, 2));
    }

    #[test]
    fn sidebar_branch_scans_wait_for_one_obsolete_pass_before_restarting() {
        let scan = SidebarBranchScan::default();
        let first = scan.begin(1).unwrap();
        assert!(scan.begin(1).is_none());
        for value in 2..100 {
            assert!(scan.begin(value).is_none());
        }
        assert_ne!(scan.generation.load(Ordering::Relaxed), first);
        assert!(!scan.finish(first));
        let next = scan.begin(99).unwrap();
        assert!(scan.finish(next));
        assert!(scan.begin(99).is_none());
        scan.invalidate();
        assert!(scan.begin(99).is_some());
    }

    #[test]
    fn groups_sessions_by_calendar_period() {
        let today = NaiveDate::from_ymd_opt(2026, 8, 12).unwrap();
        let cases = [
            ((2026, 8, 12), SessionDateGroup::Today),
            ((2026, 8, 11), SessionDateGroup::Yesterday),
            ((2026, 8, 10), SessionDateGroup::ThisWeek),
            ((2026, 8, 1), SessionDateGroup::ThisMonth),
            ((2026, 1, 1), SessionDateGroup::ThisYear),
            ((2025, 12, 31), SessionDateGroup::More),
        ];

        for ((year, month, day), expected) in cases {
            let session_date = NaiveDate::from_ymd_opt(year, month, day).unwrap();
            assert_eq!(session_date_group_for_dates(session_date, today), expected);
        }
    }

    #[test]
    fn future_sessions_stay_in_today() {
        let today = NaiveDate::from_ymd_opt(2026, 8, 12).unwrap();
        let tomorrow = NaiveDate::from_ymd_opt(2026, 8, 13).unwrap();
        assert_eq!(
            session_date_group_for_dates(tomorrow, today),
            SessionDateGroup::Today
        );
    }

    #[test]
    fn collapsed_sidebar_group_keeps_only_its_header_and_spacer() {
        let sessions = [Uuid::from_u128(1), Uuid::from_u128(2)];
        let group = SidebarGroup::Updated(SessionDateGroup::Today);
        let mut expanded = Vec::new();
        append_sidebar_group_rows(&mut expanded, group, &sessions, false, false);
        assert_eq!(
            expanded,
            vec![
                SidebarRow::Header(group),
                SidebarRow::Session(sessions[0]),
                SidebarRow::Session(sessions[1]),
                SidebarRow::GroupSpacer,
            ]
        );

        let mut collapsed = Vec::new();
        append_sidebar_group_rows(&mut collapsed, group, &sessions, true, false);
        assert_eq!(
            collapsed,
            vec![SidebarRow::Header(group), SidebarRow::GroupSpacer,]
        );
    }

    #[test]
    fn hidden_project_sessions_keep_a_keyboard_reveal_row() {
        let group = SidebarGroup::Project(Uuid::from_u128(1));
        let mut expanded = Vec::new();
        append_sidebar_group_rows(&mut expanded, group, &[], false, true);
        assert_eq!(
            expanded,
            vec![
                SidebarRow::Header(group),
                SidebarRow::ShowMore(group),
                SidebarRow::GroupSpacer,
            ]
        );

        let mut collapsed = Vec::new();
        append_sidebar_group_rows(&mut collapsed, group, &[], true, true);
        assert_eq!(
            collapsed,
            vec![SidebarRow::Header(group), SidebarRow::GroupSpacer]
        );
    }

    #[test]
    fn project_sessions_reveal_older_history_in_thirty_item_batches() {
        let sessions = (1..=36).map(Uuid::from_u128).collect::<Vec<_>>();
        let recent_cutoff = 100;
        let timestamps = sessions
            .iter()
            .enumerate()
            .map(|(index, session_id)| {
                (
                    *session_id,
                    if index == 0 {
                        recent_cutoff
                    } else {
                        recent_cutoff - 1
                    },
                )
            })
            .collect::<HashMap<_, _>>();

        let (initial, show_more) =
            visible_project_sessions(&sessions, &timestamps, recent_cutoff, 0);
        assert_eq!(initial, vec![sessions[0]]);
        assert!(show_more);

        let (first_batch, show_more) = visible_project_sessions(
            &sessions,
            &timestamps,
            recent_cutoff,
            SIDEBAR_PROJECT_REVEAL_BATCH,
        );
        assert_eq!(first_batch, sessions[..31]);
        assert!(show_more);

        let (all_sessions, show_more) = visible_project_sessions(
            &sessions,
            &timestamps,
            recent_cutoff,
            SIDEBAR_PROJECT_REVEAL_BATCH * 2,
        );
        assert_eq!(all_sessions, sessions);
        assert!(!show_more);
    }

    #[test]
    fn sidebar_snapshot_tracks_draft_positions_project_order_and_projectless_changes() {
        let mut projects = vec![
            Project::from_path("one".into()),
            Project::from_path("two".into()),
        ];
        let project_id = projects[0].id;
        let mut sessions = vec![AgentSession::new(project_id, ProviderKind::Codex)];
        sessions[0].detail_loaded = false;
        let id = sessions[0].id;
        let fingerprint = |sessions: &[AgentSession], projects: &[Project]| {
            sidebar_index_fingerprint(0, sessions, projects, SidebarGrouping::Updated, 0)
        };
        let original = fingerprint(&sessions, &projects);
        let snapshot = SidebarSnapshot::indexed(&sessions, &projects);
        assert_eq!(snapshot.session(&sessions, id).unwrap().id, id);
        sessions[0].status = SessionStatus::Working;
        assert_eq!(fingerprint(&sessions, &projects), original);
        assert_eq!(
            snapshot.session(&sessions, id).unwrap().status,
            SessionStatus::Working
        );

        sessions.insert(0, AgentSession::new(project_id, ProviderKind::Codex));
        let shifted = fingerprint(&sessions, &projects);
        assert_ne!(original, shifted);
        assert!(snapshot.session(&sessions, id).is_none());
        projects.swap(0, 1);
        let reordered = fingerprint(&sessions, &projects);
        assert_ne!(shifted, reordered);
        assert!(snapshot.project(&projects, project_id).is_none());
        projects[1].projectless = Some(true);
        assert_ne!(reordered, fingerprint(&sessions, &projects));
        let rebuilt = SidebarSnapshot::indexed(&sessions, &projects);
        assert_eq!(rebuilt.sessions.len(), 1);
        assert_eq!(rebuilt.session(&sessions, id).unwrap().id, id);
        assert!(
            rebuilt
                .project(&projects, project_id)
                .unwrap()
                .is_projectless()
        );
        assert!(rebuilt.session(&[], id).is_none());
        assert!(rebuilt.project(&[], project_id).is_none());
    }

    #[test]
    fn sidebar_recency_uses_last_reply_with_creation_fallback() {
        let project_id = Uuid::new_v4();
        let mut renamed_old_session = AgentSession::new(project_id, ProviderKind::Codex);
        renamed_old_session.created_at = 10;
        renamed_old_session.last_reply_at = Some(20);
        renamed_old_session.updated_at = 1_000;

        let mut newer_unanswered_session = AgentSession::new(project_id, ProviderKind::Codex);
        newer_unanswered_session.created_at = 30;
        newer_unanswered_session.last_reply_at = None;
        newer_unanswered_session.updated_at = 30;

        assert_eq!(sidebar_session_timestamp(&renamed_old_session), 20);
        assert_eq!(sidebar_session_timestamp(&newer_unanswered_session), 30);

        let mut sessions = vec![&renamed_old_session, &newer_unanswered_session];
        sort_sidebar_sessions(&mut sessions, SidebarOrdering::Newest);
        assert_eq!(sessions[0].id, newer_unanswered_session.id);

        sort_sidebar_sessions(&mut sessions, SidebarOrdering::Oldest);
        assert_eq!(sessions[0].id, renamed_old_session.id);
    }

    #[test]
    fn project_grouping_preserves_global_group_and_session_order() {
        let first_project = Uuid::from_u128(1);
        let second_project = Uuid::from_u128(2);
        let first = AgentSession::new(first_project, ProviderKind::Codex);
        let second = AgentSession::new(second_project, ProviderKind::Codex);
        let third = AgentSession::new(first_project, ProviderKind::Codex);

        let groups = project_sidebar_groups(&[&second, &first, &third], &HashSet::new());

        assert_eq!(
            groups,
            vec![
                (SidebarGroup::Project(second_project), vec![second.id]),
                (
                    SidebarGroup::Project(first_project),
                    vec![first.id, third.id]
                ),
            ]
        );
    }

    #[test]
    fn projectless_sessions_share_one_trailing_group() {
        let ordinary_project = Uuid::from_u128(1);
        let first_projectless_project = Uuid::from_u128(2);
        let second_projectless_project = Uuid::from_u128(3);
        let first_projectless = AgentSession::new(first_projectless_project, ProviderKind::Codex);
        let ordinary = AgentSession::new(ordinary_project, ProviderKind::Codex);
        let second_projectless = AgentSession::new(second_projectless_project, ProviderKind::Codex);

        let groups = project_sidebar_groups(
            &[&first_projectless, &ordinary, &second_projectless],
            &HashSet::from([first_projectless_project, second_projectless_project]),
        );

        assert_eq!(
            groups,
            vec![
                (SidebarGroup::Project(ordinary_project), vec![ordinary.id]),
                (
                    SidebarGroup::Projectless,
                    vec![first_projectless.id, second_projectless.id]
                ),
            ]
        );
    }

    #[test]
    fn sidebar_uses_project_kind_even_for_a_different_host_os() {
        let mut project = Project::from_path(r"C:\private\projects\task".into());
        project.projectless = Some(true);
        assert!(project.is_projectless());
    }

    #[test]
    fn persisted_worktree_branches_supply_sidebar_labels() {
        let local = SessionWorkspace::Local;
        let planned = SessionWorkspace::NewWorktree {
            base_branch: Some("develop".to_owned()),
        };
        let worktree = SessionWorkspace::Worktree {
            path: PathBuf::from("/tmp/worktree"),
            branch: "feature/sidebar".to_owned(),
        };

        assert_eq!(persisted_sidebar_branch_label(&local), None);
        assert_eq!(persisted_sidebar_branch_label(&planned), Some("develop"));
        assert_eq!(
            persisted_sidebar_branch_label(&worktree),
            Some("feature/sidebar")
        );
    }

    #[test]
    fn pending_session_replaces_sidebar_selection_immediately() {
        let current = Uuid::from_u128(1);
        let pending = Uuid::from_u128(2);

        assert!(!sidebar_session_selected(
            Some(current),
            Some(pending),
            current
        ));
        assert!(sidebar_session_selected(
            Some(current),
            Some(pending),
            pending
        ));
        assert!(sidebar_session_selected(Some(current), None, current));
    }

    #[test]
    fn selected_session_uses_nearest_bottom_edge_for_an_unmeasured_lower_row() {
        let target = Uuid::from_u128(31);
        let group = SidebarGroup::Updated(SessionDateGroup::Today);
        let mut rows = vec![SidebarRow::Header(group)];
        rows.extend((1..=40).map(|id| SidebarRow::Session(Uuid::from_u128(id))));
        rows.push(SidebarRow::GroupSpacer);

        let index = sidebar_session_row_index(&rows, target).unwrap();
        let offset = sidebar_bottom_aligned_offset(&rows, index, px(400.0));

        assert_eq!(index, 31);
        assert_eq!(offset.item_ix, 24);
        assert_eq!(offset.offset_in_item, px(16.0));
        let visible_height = rows[offset.item_ix..=index]
            .iter()
            .copied()
            .map(sidebar_row_height)
            .fold(Pixels::ZERO, |height, row| height + row)
            - offset.offset_in_item;
        assert_eq!(visible_height, px(400.0));
        assert_eq!(sidebar_session_row_index(&rows, Uuid::from_u128(41)), None);
    }

    #[test]
    fn collapsed_group_attention_orders_failed_over_waiting_over_unread() {
        assert_eq!(
            session_attention_indicator(SessionStatus::Idle, false),
            None
        );
        assert_eq!(
            session_attention_indicator(SessionStatus::Idle, true),
            Some(CollapsedGroupAttention::Unread)
        );
        assert_eq!(
            session_attention_indicator(SessionStatus::Waiting, false),
            Some(CollapsedGroupAttention::Waiting)
        );
        assert_eq!(
            session_attention_indicator(SessionStatus::Failed, true),
            Some(CollapsedGroupAttention::Failed)
        );

        let merged = CollapsedGroupAttention::merge(None, CollapsedGroupAttention::Unread);
        assert_eq!(merged, Some(CollapsedGroupAttention::Unread));
        let merged = CollapsedGroupAttention::merge(merged, CollapsedGroupAttention::Waiting);
        assert_eq!(merged, Some(CollapsedGroupAttention::Waiting));
        let merged = CollapsedGroupAttention::merge(merged, CollapsedGroupAttention::Failed);
        assert_eq!(merged, Some(CollapsedGroupAttention::Failed));
        let merged = CollapsedGroupAttention::merge(merged, CollapsedGroupAttention::Unread);
        assert_eq!(merged, Some(CollapsedGroupAttention::Failed));
    }
}
