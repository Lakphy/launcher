//! Per-provider settings page using Launcher's two-card floating layout:
//!
//! - Left floating card: provider identity, enable/disable toggle, and a
//!   tailored submenu whose entries match the capabilities this agent exposes
//!   (General, Models, Built-in Commands, Usage, Quota, Skills, MCP).
//! - Right floating card: scrollable detail view for the active submenu tab.
//!
//! All provider inspection runs off the UI thread through `Command::InspectProvider`
//! and lands in `ProviderPageState::inspections`; render reads only in-memory
//! snapshots.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui_component::input::{Input, InputState};
use launcher_client::composer::CommandScope;
use launcher_client::provider_inspect::{
    McpTransportKind, ProviderDirectoryInfo, ProviderInspectSnapshot, ProviderMcpServer,
    ProviderSkillInfo,
};

use super::settings::{abbreviate_home_path, detection_checked_label};
use super::usage_page::{
    format_count, format_day_short, format_percent, format_tokens_compact, format_usd,
    usage_provider_color, window_choice_label,
};
use super::*;
use crate::usage_history::{UsageHistory, UsageProvider, UsageWindow, WINDOW_CHOICES};

const PROVIDER_SUBNAV_WIDTH: f32 = 238.0;
const PROVIDER_DETAIL_MAX_WIDTH: f32 = 820.0;
// Name, one line of metadata and padding. Visible rows measure their actual
// heights, including wrapped labels and sub-provider headings.
const MODEL_ROW_HEIGHT_HINT: f32 = 60.0;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ProviderSection {
    General,
    Models,
    Commands,
    Usage,
    Quota,
    Skills,
    Mcp,
}

impl ProviderSection {
    pub(super) fn id(self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Models => "models",
            Self::Commands => "commands",
            Self::Usage => "usage",
            Self::Quota => "quota",
            Self::Skills => "skills",
            Self::Mcp => "mcp",
        }
    }

    pub(super) fn icon(self) -> &'static str {
        match self {
            Self::General => "icons/settings.svg",
            Self::Models => "icons/sparkle.svg",
            Self::Commands => "icons/slash.svg",
            Self::Usage => "icons/chart-column.svg",
            Self::Quota => "icons/chart-quota.svg",
            Self::Skills => "icons/zap.svg",
            Self::Mcp => "icons/server.svg",
        }
    }

    pub(super) fn label(self, provider: ProviderKind) -> String {
        match self {
            Self::General => tr!("provider_page.section_general"),
            Self::Models if provider == ProviderKind::Amp => tr!("provider_page.section_modes"),
            Self::Models => tr!("provider_page.section_models"),
            Self::Commands => tr!("provider_page.section_commands"),
            Self::Usage => tr!("provider_page.section_usage"),
            Self::Quota => tr!("provider_page.section_quota"),
            Self::Skills => tr!("provider_page.section_skills"),
            Self::Mcp => tr!("provider_page.section_mcp"),
        }
    }
}

/// Tailored submenu sections for a given provider based on the capabilities
/// that agent platform actually exposes in Launcher.
pub(super) fn sections_for_provider(provider: ProviderKind) -> Vec<ProviderSection> {
    let mut sections = vec![
        ProviderSection::General,
        ProviderSection::Models,
        ProviderSection::Commands,
    ];
    if provider.supports_usage_history() {
        sections.push(ProviderSection::Usage);
    }
    sections.push(ProviderSection::Quota);
    sections.push(ProviderSection::Skills);
    if provider.supports_mcp() {
        sections.push(ProviderSection::Mcp);
    }
    sections
}

pub(super) fn usage_provider_for(provider: ProviderKind) -> Option<UsageProvider> {
    match provider {
        ProviderKind::Claude => Some(UsageProvider::Claude),
        ProviderKind::Codex => Some(UsageProvider::Codex),
        ProviderKind::Antigravity => Some(UsageProvider::Antigravity),
        _ => None,
    }
}

type ProviderInspectionContext = (Option<PathBuf>, Option<String>);

#[derive(Clone, Eq, PartialEq)]
struct MergedCommandsKey {
    provider: ProviderKind,
    inspection_generation: u64,
    reported_generation: u64,
    selected_session: Option<Uuid>,
    selected_project: Option<Uuid>,
    context: ProviderInspectionContext,
}

struct MergedCommandsCache {
    key: MergedCommandsKey,
    commands: Rc<Vec<SlashCommand>>,
}

#[derive(Clone, Eq, PartialEq)]
enum DetailListKey {
    Models {
        provider: ProviderKind,
        query: SharedString,
    },
    Inspection {
        source: MergedCommandsKey,
        section: ProviderSection,
        query: SharedString,
    },
}

#[derive(Clone)]
enum DetailListItem {
    Banner(String),
    Presets,
    Model {
        model_index: usize,
        group_index: usize,
        group_size: usize,
        group_title: Option<SharedString>,
    },
    Command {
        filtered_index: usize,
        total: usize,
        command_index: usize,
        description: String,
    },
    Skill {
        filtered_index: usize,
        total: usize,
        skill_index: usize,
    },
    Mcp {
        filtered_index: usize,
        total: usize,
        server_index: usize,
    },
    Empty {
        title: String,
        hint: String,
    },
    Dirs,
}

struct DetailListCache {
    key: DetailListKey,
    items: Option<Rc<Vec<DetailListItem>>>,
}

pub(super) struct ProviderPageState {
    pub(super) section: ProviderSection,
    section_by_provider: HashMap<ProviderKind, ProviderSection>,
    pub(super) filter_input: Entity<InputState>,
    filter_window: gpui::AnyWindowHandle,
    filter_query: SharedString,
    subnav_scroll: ScrollHandle,
    subnav_scrollbar: Rc<ScrollbarState>,
    detail_scroll: ScrollHandle,
    detail_scrollbar: Rc<ScrollbarState>,
    detail_list_state: ListState,
    detail_list_scrollbar: Rc<ScrollbarState>,
    merged_commands_cache: RefCell<Option<MergedCommandsCache>>,
    detail_list_cache: RefCell<Option<DetailListCache>>,
    subnav_focus: [FocusHandle; 7],
    /// Completed inspection snapshots paired with the exact workspace/binary
    /// context they were fetched for, so a failed reload for project B can
    /// never label project A's snapshot as current for B.
    pub(super) inspections:
        HashMap<ProviderKind, (ProviderInspectionContext, ProviderInspectSnapshot)>,
    inspection_pending: HashMap<ProviderKind, ProviderInspectionContext>,
    inspection_errors: HashMap<ProviderKind, (ProviderInspectionContext, String)>,
    inspection_generation: HashMap<ProviderKind, u64>,
    pub(super) editor_modal: Option<provider_editors::ProviderEditorModal>,
    pub(super) editor_dialog: Option<gpui_component::dialog::DialogId>,
    pub(super) pending_delete: Option<provider_editors::PendingDeleteTarget>,
    pub(super) pending_deletes: HashSet<provider_editors::PendingDeleteTarget>,
    pub(super) mcp_toggle_pending: HashSet<String>,
}

impl ProviderPageState {
    pub(super) fn new(filter_input: Entity<InputState>, window: &Window, cx: &mut App) -> Self {
        Self {
            section: ProviderSection::General,
            section_by_provider: HashMap::new(),
            filter_input,
            filter_window: window.window_handle(),
            filter_query: SharedString::default(),
            subnav_scroll: ScrollHandle::new(),
            subnav_scrollbar: ScrollbarState::new(),
            detail_scroll: ScrollHandle::new(),
            detail_scrollbar: ScrollbarState::new(),
            detail_list_state: ListState::new(0, ListAlignment::Top, px(240.0)),
            detail_list_scrollbar: ScrollbarState::new(),
            merged_commands_cache: RefCell::new(None),
            detail_list_cache: RefCell::new(None),
            subnav_focus: std::array::from_fn(|_| cx.focus_handle().tab_stop(true)),
            inspections: HashMap::new(),
            inspection_pending: HashMap::new(),
            inspection_errors: HashMap::new(),
            inspection_generation: HashMap::new(),
            editor_modal: None,
            editor_dialog: None,
            pending_delete: None,
            pending_deletes: HashSet::new(),
            mcp_toggle_pending: HashSet::new(),
        }
    }

    fn filter_field(&self, id: &'static str) -> Input {
        crate::ui::text_field::filter_input(
            id,
            &self.filter_input,
            tr!("provider_page.filter_placeholder"),
        )
        .flex_1()
        .max_w(px(320.0))
    }

    pub(super) fn update_filter(&mut self, cx: &App) {
        self.filter_query = crate::ui::text_field::filter_query(self.filter_input.read(cx));
    }

    fn reset_filter(&mut self, cx: &mut App) {
        self.filter_query = SharedString::default();
        self.detail_list_state.scroll_to(ListOffset::default());
        // Provider navigation also comes from commands without a Window.
        // Clear the Kit editor and its undo stack in its owning window before
        // the next frame, after the navigation handler releases that window.
        let window = self.filter_window;
        let input = self.filter_input.clone();
        cx.defer(move |cx| {
            let _ = window.update(cx, |_, window, cx| {
                input.update(cx, |state, cx| state.set_value("", window, cx));
            });
        });
    }

    /// Clear transient UI state (pending inline confirmations and any
    /// non-saving editor modal) when navigating away from a provider/section.
    pub(super) fn reset_transient_state(&mut self) {
        self.pending_delete = None;
        if self
            .editor_modal
            .as_ref()
            .is_some_and(|modal| !modal.is_saving())
        {
            self.editor_modal = None;
        }
    }

    fn cached_detail_items(
        &self,
        key: DetailListKey,
        build: impl FnOnce() -> Vec<DetailListItem>,
    ) -> Rc<Vec<DetailListItem>> {
        let previous_top = match self.detail_list_cache.borrow().as_ref() {
            Some(cache) if cache.key == key => {
                if let Some(items) = &cache.items {
                    return Rc::clone(items);
                }
                // An asynchronous discovery refreshed this same search.
                Some(self.detail_list_state.logical_scroll_top())
            }
            _ => None,
        };
        let items = Rc::new(build());
        let count = items.len();
        if matches!(key, DetailListKey::Models { .. }) {
            self.detail_list_state
                .reset_with_uniform_height(count, px(MODEL_ROW_HEIGHT_HINT));
            if let Some(mut top) = previous_top {
                top.item_ix = top.item_ix.min(count.saturating_sub(1));
                self.detail_list_state.scroll_to(top);
            }
        } else {
            self.detail_list_state.reset(count);
        }
        *self.detail_list_cache.borrow_mut() = Some(DetailListCache {
            key,
            items: Some(Rc::clone(&items)),
        });
        items
    }

    /// Preserve a single snapshot for the list measurement and paint passes.
    fn detail_list(
        &self,
        section: ProviderSection,
        items: Rc<Vec<DetailListItem>>,
        render: impl Fn(DetailListItem, bool, &mut App) -> AnyElement + 'static,
    ) -> Div {
        let rows = list(self.detail_list_state.clone(), move |index, _, cx| {
            let Some(item) = items.get(index) else {
                return div().into_any_element();
            };
            render(item.clone(), index + 1 == items.len(), cx)
        })
        .size_full();
        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .relative()
            .child(rows)
            .when(section == ProviderSection::Models, |pane| {
                pane.child(crate::ui::list_hints::keep_item_height_hints(
                    &self.detail_list_state,
                    px(MODEL_ROW_HEIGHT_HINT),
                ))
            })
            .child(scrollbar::vertical(
                &self.detail_list_state,
                &self.detail_list_scrollbar,
            ))
    }

    /// A discovery can replace a same-length catalog without changing any
    /// inspection generation. Drop stale indices but retain the scroll anchor.
    pub(super) fn invalidate_models(&mut self, provider: ProviderKind) {
        if let Some(cache) = self.detail_list_cache.get_mut()
            && matches!(&cache.key, DetailListKey::Models { provider: current, .. } if *current == provider)
        {
            cache.items = None;
        }
    }

    /// Invalidate all cached and in-flight provider inspections (for example
    /// after a UI language switch) so stale responses cannot overwrite fresh
    /// localized data.
    pub(super) fn invalidate_inspections(&mut self) {
        self.inspections.clear();
        self.inspection_pending.clear();
        self.inspection_errors.clear();
        self.merged_commands_cache.borrow_mut().take();
        self.detail_list_cache.borrow_mut().take();
        self.detail_list_state.reset(0);
        for provider in ProviderKind::ALL {
            let entry = self.inspection_generation.entry(provider).or_insert(0);
            *entry = entry.saturating_add(1);
        }
    }

    fn section_focus_index(section: ProviderSection) -> usize {
        match section {
            ProviderSection::General => 0,
            ProviderSection::Models => 1,
            ProviderSection::Commands => 2,
            ProviderSection::Usage => 3,
            ProviderSection::Quota => 4,
            ProviderSection::Skills => 5,
            ProviderSection::Mcp => 6,
        }
    }
}

impl Launcher {
    pub(super) fn is_viewing_quota(&self) -> bool {
        self.active_page == Some(AppPage::Quota)
            || (matches!(self.active_page, Some(AppPage::Provider(_)))
                && self.provider_page.section == ProviderSection::Quota)
    }

    /// Remember the most recent commands a live session reported for
    /// `(provider, project_id)` — including an explicit empty list, which
    /// clears retracted commands instead of resurrecting stale cache entries.
    pub(super) fn record_provider_reported_commands(
        &mut self,
        provider: ProviderKind,
        project_id: Option<Uuid>,
        commands: &[crate::model::ReportedCommand],
    ) {
        self.server
            .provider_reported_commands
            .insert((provider, project_id), commands.to_vec());
        self.server.provider_reported_commands_generation = self
            .server
            .provider_reported_commands_generation
            .wrapping_add(1);
    }

    /// Best known live-reported commands for `provider` scoped to the active
    /// session and workspace so retracted commands stay removed and unrelated
    /// projects never bleed into one another.
    pub(super) fn reported_commands_for_provider(
        &self,
        provider: ProviderKind,
    ) -> Vec<crate::model::ReportedCommand> {
        if let Some(session) = self.selected_session().filter(|s| s.provider == provider) {
            if !session.available_commands.is_empty()
                || self
                    .server
                    .available_commands_received
                    .contains(&session.id)
            {
                return session.available_commands.clone();
            }
        }
        let active_project_id = self
            .selected_session()
            .map(|s| s.project_id)
            .or(self.server.state.selected_project);
        if let Some(project_id) = active_project_id {
            if let Some(cached) = self
                .server
                .provider_reported_commands
                .get(&(provider, Some(project_id)))
            {
                return cached.clone();
            }
            if let Some(session) = self.server.state.sessions.iter().rev().find(|s| {
                s.provider == provider
                    && s.project_id == project_id
                    && (!s.available_commands.is_empty()
                        || self.server.available_commands_received.contains(&s.id))
            }) {
                return session.available_commands.clone();
            }
        }
        if let Some(cached) = self
            .server
            .provider_reported_commands
            .get(&(provider, None))
        {
            return cached.clone();
        }
        Vec::new()
    }

    /// Open a provider settings page directly on a specific section in one
    /// transition (avoiding redundant syncs and notifies).
    pub(super) fn open_provider_section(
        &mut self,
        provider: ProviderKind,
        section: ProviderSection,
        cx: &mut Context<Self>,
    ) {
        self.daemon_token_revealed = false;
        self.pending_window_command = None;
        self.provider_page.reset_transient_state();
        let target_page = AppPage::Provider(provider);
        let already_on_provider = self.active_page == Some(target_page);
        self.active_page = Some(target_page);
        self.settings_scroll.set_offset(gpui::Point::default());
        if already_on_provider {
            self.select_provider_section(provider, section, cx);
        } else {
            self.enter_provider_page_at(provider, Some(section), cx);
            cx.notify();
        }
    }

    /// Prepare per-provider UI state when navigating to `AppPage::Provider(kind)`.
    pub(super) fn enter_provider_page(&mut self, provider: ProviderKind, cx: &mut Context<Self>) {
        self.enter_provider_page_at(provider, None, cx);
    }

    fn enter_provider_page_at(
        &mut self,
        provider: ProviderKind,
        requested_section: Option<ProviderSection>,
        cx: &mut Context<Self>,
    ) {
        self.provider_page.reset_transient_state();
        // Sync the binary path input to this provider's current override.
        let override_value = self
            .server
            .state
            .provider_binary_overrides
            .get(&provider)
            .cloned()
            .unwrap_or_default();
        self.provider_path_input
            .update(cx, |input, cx| input.set_content(override_value, cx));

        let available = sections_for_provider(provider);
        let remembered = self
            .provider_page
            .section_by_provider
            .get(&provider)
            .copied()
            .filter(|s| available.contains(s));
        let next_section = requested_section
            .filter(|s| available.contains(s))
            .or(remembered)
            .unwrap_or_else(|| {
                if available.contains(&self.provider_page.section) {
                    self.provider_page.section
                } else {
                    ProviderSection::General
                }
            });
        self.provider_page.section = next_section;
        self.provider_page
            .section_by_provider
            .insert(provider, next_section);
        self.provider_page.reset_filter(cx);
        self.provider_page
            .detail_scroll
            .set_offset(gpui::Point::default());

        self.ensure_provider_inspection(provider, false, cx);
        self.sync_provider_section_data(provider, next_section, cx);
    }

    pub(super) fn select_provider_section(
        &mut self,
        provider: ProviderKind,
        section: ProviderSection,
        cx: &mut Context<Self>,
    ) {
        if !sections_for_provider(provider).contains(&section) {
            return;
        }
        if self.provider_page.section == section {
            return;
        }
        self.provider_page.section = section;
        self.provider_page.reset_transient_state();
        self.provider_page
            .section_by_provider
            .insert(provider, section);
        self.provider_page.reset_filter(cx);
        self.provider_page
            .detail_scroll
            .set_offset(gpui::Point::default());
        self.sync_provider_section_data(provider, section, cx);
        cx.notify();
    }

    fn sync_provider_section_data(
        &mut self,
        provider: ProviderKind,
        section: ProviderSection,
        cx: &mut Context<Self>,
    ) {
        match section {
            ProviderSection::Usage => {
                self.ensure_usage_history(false, cx);
            }
            ProviderSection::Quota => {
                self.open_quota_history_for(provider, cx);
                self.maybe_refresh_plan_usage(cx);
            }
            ProviderSection::Commands | ProviderSection::Skills | ProviderSection::Mcp => {
                self.ensure_provider_inspection(provider, false, cx);
            }
            ProviderSection::General | ProviderSection::Models => {}
        }
    }

    fn show_provider_location(&mut self, path: &Path, directory: bool, cx: &mut Context<Self>) {
        let folder = if directory {
            Some(path.to_owned())
        } else {
            let raw = path.to_string_lossy();
            let windows = raw.starts_with("\\\\") || raw.as_bytes().get(1) == Some(&b':');
            raw.rfind(|c| c == '/' || (windows && c == '\\'))
                .map(|i| PathBuf::from(&raw[..=i]))
        };
        self.pick_host_path(HostPickerMode::File, folder, cx, |_, path, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(
                path.to_string_lossy().into_owned(),
            ));
        });
    }

    pub(super) fn active_provider_project_root(&self) -> Option<PathBuf> {
        self.selected_workspace_path()
            .map(std::path::Path::to_path_buf)
    }

    fn current_inspection_context(&self, provider: ProviderKind) -> ProviderInspectionContext {
        (
            self.active_provider_project_root(),
            self.server
                .state
                .provider_binary_overrides
                .get(&provider)
                .cloned(),
        )
    }

    fn current_inspection_snapshot(
        &self,
        provider: ProviderKind,
    ) -> Option<&ProviderInspectSnapshot> {
        let expected = self.current_inspection_context(provider);
        self.provider_page
            .inspections
            .get(&provider)
            .filter(|(ctx, _)| *ctx == expected)
            .map(|(_, snapshot)| snapshot)
    }

    fn is_inspection_pending(&self, provider: ProviderKind) -> bool {
        let expected = self.current_inspection_context(provider);
        self.provider_page.inspection_pending.get(&provider) == Some(&expected)
    }

    fn current_inspection_error(&self, provider: ProviderKind) -> Option<String> {
        let expected = self.current_inspection_context(provider);
        self.provider_page
            .inspection_errors
            .get(&provider)
            .filter(|(ctx, _)| *ctx == expected)
            .map(|(_, message)| message.clone())
    }

    pub(super) fn ensure_provider_inspection(
        &mut self,
        provider: ProviderKind,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        let context_key = self.current_inspection_context(provider);
        let (project_root, binary_override) = context_key.clone();

        if !force
            && self
                .provider_page
                .inspections
                .get(&provider)
                .is_some_and(|(ctx, _)| *ctx == context_key)
        {
            return;
        }
        if !force && self.provider_page.inspection_pending.get(&provider) == Some(&context_key) {
            return;
        }

        let generation = {
            let entry = self
                .provider_page
                .inspection_generation
                .entry(provider)
                .or_insert(0);
            *entry += 1;
            *entry
        };
        self.provider_page
            .inspection_pending
            .insert(provider, context_key.clone());
        self.provider_page.inspection_errors.remove(&provider);

        let daemon = self.server.daemon.client();
        let origin = daemon.clone();
        let started = Instant::now();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    match daemon.request(
                        Uuid::nil(),
                        Uuid::nil(),
                        launcher_client::Command::InspectProvider {
                            provider,
                            project_root,
                            binary_override,
                        },
                    )? {
                        launcher_client::ResponsePayload::ProviderInspection { snapshot } => {
                            Ok(snapshot)
                        }
                        other => anyhow::bail!(
                            "{}",
                            tr!(
                                "errors.unexpected_daemon_response",
                                expected = "ProviderInspection",
                                actual = format!("{other:?}")
                            )
                        ),
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this
                    .provider_page
                    .inspection_generation
                    .get(&provider)
                    .copied()
                    != Some(generation)
                {
                    return;
                }
                this.provider_page.inspection_pending.remove(&provider);
                if origin.is_disconnected()
                    || !origin.same_connection(&this.server.daemon.client())
                    || this.current_inspection_context(provider) != context_key
                {
                    cx.notify();
                    return;
                }
                match result {
                    Ok(snapshot) => {
                        this.provider_page.inspection_errors.remove(&provider);
                        this.provider_page
                            .inspections
                            .insert(provider, (context_key, snapshot));
                        this.provider_page.merged_commands_cache.borrow_mut().take();
                        this.provider_page.detail_list_cache.get_mut().take_if(|cache| {
                            matches!(&cache.key, DetailListKey::Inspection { source, .. } if source.provider == provider)
                        });
                    }
                    Err(error) => {
                        let mut event = launcher_diagnostics::Event::new("provider.inspect_failed");
                        event.provider = Some(provider.id());
                        event.operation = Some("inspect_provider");
                        event.elapsed_ms = Some(started.elapsed().as_millis() as u64);
                        event.describe_error(error.root_cause());
                        event.error();
                        let message = error.to_string();
                        this.provider_page
                            .inspection_errors
                            .insert(provider, (context_key, message.clone()));
                        this.show_toast(message);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Insert a slash command or skill invocation directly into the active
    /// chat composer and return to the chat route so the user can run it.
    fn insert_slash_in_composer(
        &mut self,
        provider: ProviderKind,
        slash_text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let insertion = format!("{slash_text} ");
        // If the current session is an unstarted draft on a different provider
        // and this provider is enabled, switch the draft to this provider so
        // the command runs against the expected agent.
        if self.provider_enabled(provider)
            && let Some(session) = self.selected_session_mut()
            && !session.has_started()
            && session.provider != provider
        {
            session.provider = provider;
            session.model = None;
            session.reasoning_effort = None;
            session.service_tier = None;
            session.context_window = None;
            self.server.state.last_provider = provider;
            self.save();
            self.refresh_composer_sources(cx);
        }
        self.active_page = None;
        self.composer
            .update(cx, |input, cx| input.set_content(insertion, cx));
        self.schedule_composer_draft_save(cx);
        let focus = self.composer_focus(cx);
        window.focus(&focus, cx);
        cx.notify();
    }

    /// Two-column floating-card container for a single provider's settings page,
    /// mirroring the session page's two large floating surfaces separated by
    /// `WINDOW_EDGE_INSET`.
    pub(super) fn render_provider_two_card_body(
        &self,
        provider: ProviderKind,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let theme = Theme::current(cx);
        let left_card = self.render_provider_subnav_card(provider, &theme, cx);
        let right_card = self.render_provider_detail_card(provider, window, &theme, cx);

        div()
            .id("provider-two-card-shell")
            .track_focus(&self.page_focus)
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .gap(tokens::size::window_edge_inset())
            .child(left_card)
            .child(right_card)
    }

    // ── Left floating card: provider header, toggle switch, and submenu ────

    fn render_provider_subnav_card(
        &self,
        provider: ProviderKind,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let probe = self.provider_probe(provider);
        let installed = probe.is_some_and(|p| p.installed);
        let disabled = self.server.state.disabled_providers.contains(&provider);
        let enabled = !disabled;
        let version = self
            .server
            .provider_versions
            .get(&provider)
            .and_then(|v| v.as_deref());
        let version_pending = self
            .server
            .provider_version_probes_pending
            .contains(&provider);

        let status_label = if !installed {
            tr!("provider_page.status_not_installed")
        } else if disabled {
            tr!("provider_page.status_disabled")
        } else if let Some(v) = version {
            format!("v{v}")
        } else if version_pending {
            tr!("common.checking")
        } else {
            tr!("provider_page.status_installed")
        };

        let header = div()
            .flex_none()
            .px(px(14.0))
            .pt(px(14.0))
            .pb(px(12.0))
            .border_b_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .w(px(34.0))
                            .h(px(34.0))
                            .flex_none()
                            .rounded(tokens::radius::md())
                            .bg(theme.overlay)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(provider_brand_mark(
                                provider,
                                18.0,
                                if !installed {
                                    0.4
                                } else if disabled {
                                    0.6
                                } else {
                                    1.0
                                },
                                theme,
                            )),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(tokens::font::headline())
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .truncate()
                                    .child(provider.display_name()),
                            )
                            .child(
                                div()
                                    .mt(px(2.0))
                                    .flex()
                                    .items_center()
                                    .gap(px(5.0))
                                    .text_size(tokens::font::caption())
                                    .text_color(theme.text_tertiary)
                                    .child(
                                        div().truncate().child(SharedString::from(status_label)),
                                    ),
                            ),
                    ),
            )
            // Enable / disable toggle lives prominently on the left card.
            .child(
                div()
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(tokens::radius::md())
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.raised)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(tokens::font::subhead())
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if installed {
                                        theme.text
                                    } else {
                                        theme.text_tertiary
                                    })
                                    .child(if enabled && installed {
                                        tr!("provider_page.toggle_enabled")
                                    } else if !installed {
                                        tr!("provider_page.status_not_installed")
                                    } else {
                                        tr!("provider_page.toggle_disabled")
                                    }),
                            )
                            .child(
                                div()
                                    .mt(px(1.0))
                                    .text_size(tokens::font::caption())
                                    .text_color(theme.text_tertiary)
                                    .truncate()
                                    .child(SharedString::from(provider.command())),
                            ),
                    )
                    .child(toggle_switch(
                        SharedString::from(format!("provider-card-toggle-{}", provider.id())),
                        tr!("providers.enable", provider = provider.display_name()),
                        installed && enabled,
                        !installed,
                        *theme,
                        cx,
                        move |this, _, cx| {
                            if installed {
                                this.set_provider_enabled(provider, disabled, cx);
                            }
                        },
                    )),
            );

        let sections = sections_for_provider(provider);
        let active_section = if sections.contains(&self.provider_page.section) {
            self.provider_page.section
        } else {
            ProviderSection::General
        };

        let mut nav = div()
            .id("provider-sections")
            .role(gpui::Role::TabList)
            .aria_orientation(gpui::Orientation::Vertical)
            .aria_label(provider.display_name())
            .w_full()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .tab_group();

        for (idx, section) in sections.iter().copied().enumerate() {
            let selected = section == active_section;
            let count = self.provider_section_badge_count(provider, section);
            let foreground = if selected {
                theme.text
            } else {
                theme.text_secondary
            };
            let focus_handle =
                &self.provider_page.subnav_focus[ProviderPageState::section_focus_index(section)];
            let sections_for_keys = sections.clone();

            let label = SharedString::from(section.label(provider));
            nav = nav.child(
                button(
                    SharedString::from(format!(
                        "provider-subnav-{}-{}",
                        provider.id(),
                        section.id()
                    )),
                    ButtonVariant::Ghost,
                    ButtonSize::Md,
                    false,
                    &theme,
                )
                .track_focus(focus_handle)
                .role(gpui::Role::Tab)
                .accessibility_label(label.clone())
                .aria_selected(selected)
                .tab_stop(selected)
                .w_full()
                .min_w_0()
                .h(px(tokens::size::ROW_STANDARD))
                .when(selected, |el| el.bg(theme.overlay))
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(tokens::space::sm())
                        .text_size(tokens::font::body())
                        .line_height(tokens::font::body_line())
                        .text_color(foreground)
                        .when(selected, |el| el.font_weight(FontWeight::MEDIUM))
                        .child(
                            div()
                                .size(tokens::size::control_xs())
                                .flex_none()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(icon(section.icon(), tokens::size::ICON_SM, foreground)),
                        )
                        .child(div().flex_1().min_w_0().truncate().child(label))
                        .when_some(count, |el, count| {
                            let bg = if selected {
                                theme.surface
                            } else {
                                theme.overlay
                            };
                            el.child(
                                tag(bg, theme.text_tertiary, gpui::transparent_black())
                                    .rounded(px(9999.0))
                                    .child(SharedString::from(count.to_string())),
                            )
                        }),
                )
                .on_activation(cx, move |this, _, cx| {
                    this.select_provider_section(provider, section, cx);
                })
                .on_key_down(cx.listener(
                    move |this, event: &KeyDownEvent, window, cx| {
                        if event.keystroke.modifiers.modified() {
                            return;
                        }
                        let target_idx = match event.keystroke.key.as_str() {
                            "down" => (idx + 1) % sections_for_keys.len(),
                            "up" => (idx + sections_for_keys.len() - 1) % sections_for_keys.len(),
                            "home" => 0,
                            "end" => sections_for_keys.len().saturating_sub(1),
                            _ => return,
                        };
                        let target = sections_for_keys[target_idx];
                        let focus = &this.provider_page.subnav_focus
                            [ProviderPageState::section_focus_index(target)];
                        window.focus(focus, cx);
                        this.select_provider_section(provider, target, cx);
                        cx.stop_propagation();
                    },
                )),
            );
        }

        div()
            .id("provider-subnav-floating-surface")
            .w(px(PROVIDER_SUBNAV_WIDTH))
            .flex_none()
            .h_full()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme.surface)
            .rounded(tokens::radius::lg())
            .border_1()
            .border_color(theme.border)
            .overflow_hidden()
            .child(header)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .relative()
                    .child(
                        div()
                            .id("provider-subnav-scroll")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.provider_page.subnav_scroll)
                            .p(px(8.0))
                            .child(nav),
                    )
                    .child(scrollbar::vertical(
                        &self.provider_page.subnav_scroll,
                        &self.provider_page.subnav_scrollbar,
                    )),
            )
    }

    fn provider_section_badge_count(
        &self,
        provider: ProviderKind,
        section: ProviderSection,
    ) -> Option<usize> {
        match section {
            ProviderSection::General | ProviderSection::Usage | ProviderSection::Quota => None,
            ProviderSection::Models => {
                let count = self.provider_probe(provider).map_or(0, |p| p.models.len());
                (count > 0).then_some(count)
            }
            ProviderSection::Commands => {
                let snapshot = self.current_inspection_snapshot(provider)?;
                Some(
                    self.cached_merged_provider_commands(provider, snapshot)
                        .len(),
                )
            }
            ProviderSection::Skills => self
                .current_inspection_snapshot(provider)
                .map(|s| s.skills.len()),
            ProviderSection::Mcp => self
                .current_inspection_snapshot(provider)
                .map(|s| s.mcp_servers.len()),
        }
    }

    // ── Right floating card: detail surface ────────────────────────────────

    fn render_provider_detail_card(
        &self,
        provider: ProviderKind,
        window: &Window,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let sections = sections_for_provider(provider);
        let active_section = if sections.contains(&self.provider_page.section) {
            self.provider_page.section
        } else {
            ProviderSection::General
        };

        let (header_actions, body): (Option<AnyElement>, AnyElement) = match active_section {
            ProviderSection::General => (
                None,
                self.render_provider_general_detail(provider, theme, cx),
            ),
            ProviderSection::Models => (
                None,
                self.render_provider_models_detail(provider, theme, cx),
            ),
            ProviderSection::Commands => (
                None,
                self.render_provider_commands_detail(provider, theme, cx),
            ),
            ProviderSection::Usage => self.render_provider_usage_detail(provider, theme, cx),
            ProviderSection::Quota => {
                self.render_provider_quota_detail(provider, window, theme, cx)
            }
            ProviderSection::Skills => {
                let add_btn = provider_editors::primary_action_button(
                    SharedString::from(format!("provider-skill-new-{}", provider.id())),
                    tr!("provider_page.new_skill"),
                    false,
                    false,
                    theme,
                    cx,
                    move |this, window, cx| this.open_create_skill_modal(provider, window, cx),
                )
                .into_any_element();
                (
                    Some(add_btn),
                    self.render_provider_skills_detail(provider, theme, cx),
                )
            }
            ProviderSection::Mcp => {
                let add_btn = provider_editors::primary_action_button(
                    SharedString::from(format!("provider-mcp-new-{}", provider.id())),
                    tr!("provider_page.add_mcp"),
                    false,
                    false,
                    theme,
                    cx,
                    move |this, window, cx| this.open_create_mcp_modal(provider, window, cx),
                )
                .into_any_element();
                (
                    Some(add_btn),
                    self.render_provider_mcp_detail(provider, theme, cx),
                )
            }
        };

        let full_width = matches!(
            active_section,
            ProviderSection::Quota | ProviderSection::Usage
        );
        let top_bar = div()
            .flex_none()
            .min_h(px(52.0))
            .px(px(24.0))
            .py(px(12.0))
            .border_b_1()
            .border_color(theme.border)
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .child(
                div()
                    .text_size(tokens::font::title())
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .truncate()
                    .child(SharedString::from(active_section.label(provider))),
            )
            .children(header_actions);

        let virtualized_section = matches!(
            active_section,
            ProviderSection::Models
                | ProviderSection::Commands
                | ProviderSection::Skills
                | ProviderSection::Mcp
        );
        div()
            .id("provider-detail-floating-surface")
            .flex_1()
            .min_w_0()
            .h_full()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme.surface)
            .rounded(tokens::radius::lg())
            .border_1()
            .border_color(theme.border)
            .overflow_hidden()
            .child(top_bar)
            .child(if virtualized_section {
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .flex_col()
                    .child(body)
            } else {
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .relative()
                    .child(
                        div()
                            .id("provider-detail-scroll")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.provider_page.detail_scroll)
                            .px(px(24.0))
                            .pt(px(18.0))
                            .pb(px(36.0))
                            .child(
                                div()
                                    .w_full()
                                    .when(!full_width, |el| {
                                        el.max_w(px(PROVIDER_DETAIL_MAX_WIDTH)).mx_auto()
                                    })
                                    .child(body),
                            ),
                    )
                    .child(scrollbar::vertical(
                        &self.provider_page.detail_scroll,
                        &self.provider_page.detail_scrollbar,
                    ))
            })
    }

    // ── Section 1: General (Path, Version, Update, Capabilities) ───────────

    fn render_provider_general_detail(
        &self,
        provider: ProviderKind,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let probe = self.provider_probe(provider);
        let installed = probe.is_some_and(|p| p.installed);
        let resolved_path = probe.filter(|p| p.installed).and_then(|p| p.path.as_ref());
        let resolved_path_full = resolved_path.map(|p| p.display().to_string());
        let resolved_path_short =
            resolved_path.map(|p| abbreviate_home_path(p, self.server.home_directory.as_deref()));

        let version = self
            .server
            .provider_versions
            .get(&provider)
            .and_then(|v| v.as_deref());
        let version_pending = self
            .server
            .provider_version_probes_pending
            .contains(&provider);
        let checking = self.server.provider_detection_remaining > 0;
        let updating =
            self.server.provider_actions.get(&provider) == Some(&ProviderAction::UpdateClient);
        let progress = self.server.provider_update_progress.get(&provider).copied();
        let cancel = progress.is_some_and(ProviderUpdateProgress::can_cancel);
        let can_update =
            cancel || self.provider_action_available(provider, ProviderAction::UpdateClient);
        let checked_label = self
            .server
            .provider_detection_checked_at
            .filter(|_| !checking)
            .map(|checked_at| detection_checked_label(checked_at.elapsed()));

        let override_value = self
            .server
            .state
            .provider_binary_overrides
            .get(&provider)
            .cloned();
        let current_input = self
            .provider_path_input
            .read(cx)
            .content()
            .trim()
            .to_owned();
        let path_dirty = current_input != override_value.as_deref().unwrap_or_default();

        let path_caption = match (&override_value, &resolved_path_full) {
            (Some(_), Some(path)) => tr!("providers.using_override", path = path),
            (Some(_), None) => tr!("providers.invalid_override"),
            (None, Some(path)) => tr!("providers.detected_at", path = path),
            (None, None) => tr!("providers.searches_path", command = provider.command()),
        };

        let recheck_btn = button(
            SharedString::from(format!("provider-recheck-{}", provider.id())),
            ButtonVariant::Secondary,
            ButtonSize::Md,
            checking || updating,
            theme,
        )
        .accessibility_label(tr!("provider_page.redetect"))
        .child(if checking {
            spinner(tokens::size::ICON_SM, theme.text_secondary).into_any_element()
        } else {
            icon(
                "icons/rotate-cw.svg",
                tokens::size::ICON_SM,
                theme.text_secondary,
            )
            .into_any_element()
        })
        .child(if checking {
            tr!("common.checking")
        } else {
            tr!("provider_page.redetect")
        })
        .when(!checking && !updating, |el| {
            el.on_activation(cx, move |this, _, cx| {
                this.refresh_provider_detection(Some(provider));
                this.ensure_provider_inspection(provider, true, cx);
                cx.notify();
            })
        });

        let can_restart = self.provider_action_available(provider, ProviderAction::Restart);
        let restarting =
            self.server.provider_actions.get(&provider) == Some(&ProviderAction::Restart);
        let restart_id = format!("provider-restart-{}", provider.id());
        let restart_btn = button(
            SharedString::from(restart_id.clone()),
            ButtonVariant::Secondary,
            ButtonSize::Md,
            !can_restart,
            theme,
        )
        .track_focus(&self.transcript_control_focus(restart_id, cx))
        .tab_stop(can_restart)
        .accessibility_label(tr!("models.restart"))
        .child(if restarting {
            spinner(tokens::size::ICON_SM, theme.text_secondary).into_any_element()
        } else {
            icon(
                "icons/power.svg",
                tokens::size::ICON_SM,
                theme.text_secondary,
            )
            .into_any_element()
        })
        .child(if restarting {
            tr!("models.restarting")
        } else {
            tr!("models.restart")
        })
        .when(can_restart, |el| {
            el.on_activation(cx, move |this, _, cx| {
                this.run_provider_action(provider, ProviderAction::Restart, cx);
            })
        });

        let update_id = format!("provider-update-{}", provider.id());
        let update_btn = button(
            SharedString::from(update_id.clone()),
            ButtonVariant::Secondary,
            ButtonSize::Md,
            !can_update,
            theme,
        )
        .track_focus(&self.transcript_control_focus(update_id, cx))
        .tab_stop(can_update)
        .accessibility_label(if cancel {
            tr!("common.cancel")
        } else {
            tr!("provider_page.update_cli")
        })
        .child(if cancel {
            icon("icons/x.svg", tokens::size::ICON_SM, theme.text_secondary).into_any_element()
        } else if updating {
            spinner(tokens::size::ICON_SM, theme.text_secondary).into_any_element()
        } else {
            icon(
                "icons/download.svg",
                tokens::size::ICON_SM,
                theme.text_secondary,
            )
            .into_any_element()
        })
        .child(if let Some(progress) = progress {
            progress.label()
        } else if updating {
            tr!("models.updating_client")
        } else {
            tr!("provider_page.update_cli")
        })
        .when(can_update, |el| {
            el.on_activation(cx, move |this, _, cx| {
                if cancel {
                    this.cancel_provider_update(provider, cx);
                } else {
                    this.run_provider_action(provider, ProviderAction::UpdateClient, cx);
                }
            })
        });

        let version_display = match version {
            Some(v) => format!("v{v}"),
            None if version_pending => tr!("common.checking"),
            None if !installed => "—".to_owned(),
            None => tr!("models.version_unknown"),
        };

        // Card 1: Installation & Version
        let mut install_card = section_card(theme)
            .child(
                div()
                    .flex()
                    .items_start()
                    .flex_wrap()
                    .justify_between()
                    .gap(px(16.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(155.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .text_size(tokens::font::headline())
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme.text)
                                            .child(tr!("provider_page.installation_title")),
                                    )
                                    .child(status_pill(
                                        if installed {
                                            tr!("provider_page.status_installed")
                                        } else {
                                            tr!("provider_page.status_not_installed")
                                        },
                                        if installed {
                                            theme.success
                                        } else {
                                            theme.text_tertiary
                                        },
                                        theme,
                                    )),
                            )
                            .child(
                                div()
                                    .mt(px(4.0))
                                    .text_size(tokens::font::subhead())
                                    .text_color(theme.text_secondary)
                                    .child(SharedString::from(checked_label.unwrap_or_else(
                                        || {
                                            tr!(
                                                "provider_page.cli_command_hint",
                                                command = provider.command()
                                            )
                                        },
                                    ))),
                            )
                            .when_some(self.instance_status(provider), |card, status| {
                                card.child(
                                    div()
                                        .mt(px(4.0))
                                        .text_size(tokens::font::caption())
                                        .text_color(theme.text_secondary)
                                        .child(status),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .tab_group()
                            .child(recheck_btn)
                            .child(restart_btn)
                            .child(update_btn),
                    ),
            )
            // Version row
            .child(
                div()
                    .mt(px(14.0))
                    .pt(px(12.0))
                    .border_t_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(
                        div()
                            .text_size(tokens::font::subhead())
                            .text_color(theme.text_tertiary)
                            .child(tr!("provider_page.version_label")),
                    )
                    .child(
                        div()
                            .font_family(crate::md::render::MONO_FAMILY)
                            .text_size(tokens::font::subhead())
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child(SharedString::from(version_display)),
                    ),
            );

        // Resolved executable path row
        if let Some(full_path) = resolved_path_full.clone() {
            let short_display = resolved_path_short.unwrap_or_else(|| full_path.clone());
            let copy_id = format!("provider-bin-path-{}", provider.id());
            let copied = self.control_was_copied(&copy_id);
            let copy_value = full_path.clone();
            let copy_id_click = copy_id.clone();
            let host_executable = PathBuf::from(&full_path);

            install_card = install_card.child(
                div()
                    .mt(px(10.0))
                    .pt(px(10.0))
                    .border_t_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .flex_none()
                            .text_size(tokens::font::subhead())
                            .text_color(theme.text_tertiary)
                            .child(tr!("provider_page.resolved_path_label")),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(crate::md::render::MONO_FAMILY)
                            .text_size(tokens::font::subhead())
                            .text_color(theme.text)
                            .child(SharedString::from(short_display)),
                    )
                    .child(
                        outlined_icon_button(
                            SharedString::from(format!("copy-bin-{}", provider.id())),
                            ButtonSize::Sm,
                            false,
                            theme,
                        )
                        .tooltip(if copied {
                            tr!("common.copied")
                        } else {
                            tr!("common.copy")
                        })
                        .child(icon(
                            if copied {
                                "icons/check.svg"
                            } else {
                                "icons/copy.svg"
                            },
                            tokens::size::ICON_XS,
                            theme.text_secondary,
                        ))
                        .on_activation(cx, move |this, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_value.clone()));
                            this.show_control_copied(&copy_id_click, cx);
                        }),
                    )
                    .map(|row| {
                        let reveal_path = host_executable;
                        row.child(
                            outlined_icon_button(
                                SharedString::from(format!("reveal-bin-{}", provider.id())),
                                ButtonSize::Sm,
                                false,
                                theme,
                            )
                            .tooltip(tr!("provider_page.reveal_in_finder"))
                            .child(icon(
                                "icons/folder-open.svg",
                                tokens::size::ICON_XS,
                                theme.text_secondary,
                            ))
                            .on_activation(cx, move |this, _, cx| {
                                this.show_provider_location(&reveal_path, false, cx);
                            }),
                        )
                    }),
            );
        }

        // Card 2: Binary Path Override
        let apply_path_btn = button(
            SharedString::from(format!("provider-path-apply-{}", provider.id())),
            ButtonVariant::Secondary,
            ButtonSize::Md,
            !path_dirty,
            theme,
        )
        .label(tr!("daemon.apply"))
        .when(path_dirty, |el| {
            el.on_activation(cx, |this, _, cx| {
                this.apply_provider_path_override(cx);
            })
        });

        let reset_path_btn = button(
            SharedString::from(format!("provider-path-reset-{}", provider.id())),
            ButtonVariant::Secondary,
            ButtonSize::Md,
            false,
            theme,
        )
        .label(tr!("common.reset"))
        .on_activation(cx, |this, _, cx| {
            this.provider_path_input
                .update(cx, |input, cx| input.clear(cx));
            this.apply_provider_path_override(cx);
        });

        let path_card = section_card(theme)
            .child(
                div()
                    .text_size(tokens::font::headline())
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.text)
                    .child(tr!("providers.binary_path")),
            )
            .child(
                div()
                    .mt(px(4.0))
                    .text_size(tokens::font::subhead())
                    .line_height(sp(18.0))
                    .text_color(theme.text_secondary)
                    .child(SharedString::from(tr!(
                        "providers.binary_path_description",
                        provider = provider.short_name()
                    ))),
            )
            .child(
                div()
                    .mt(px(12.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        TextField::new(
                            SharedString::from(format!("provider-path-field-{}", provider.id())),
                            self.provider_path_input.clone(),
                        )
                        .flex_1(),
                    )
                    .child(
                        outlined_icon_button("provider-path-browse", ButtonSize::Md, false, theme)
                            .tooltip(tr!("file_picker.show_files"))
                            .child(icon(
                                "icons/folder-open.svg",
                                tokens::size::ICON_SM,
                                theme.text_secondary,
                            ))
                            .on_activation(cx, move |this, _, cx| {
                                this.pick_host_path(
                                    HostPickerMode::File,
                                    None,
                                    cx,
                                    move |this, path, cx| {
                                        if this.active_page == Some(AppPage::Provider(provider)) {
                                            this.provider_path_input.update(cx, |field, cx| {
                                                field.set_content(
                                                    path.to_string_lossy().into_owned(),
                                                    cx,
                                                )
                                            });
                                            cx.notify();
                                        }
                                    },
                                );
                            }),
                    )
                    .child(apply_path_btn)
                    .when(override_value.is_some(), |row| row.child(reset_path_btn)),
            )
            .child(
                div()
                    .mt(px(8.0))
                    .text_size(tokens::font::caption())
                    .text_color(theme.text_tertiary)
                    .child(SharedString::from(path_caption)),
            );

        // Card 3: Capabilities & Config directory
        let inspection = self.current_inspection_snapshot(provider);
        let config_dir = inspection.and_then(|s| s.config_dir.clone());
        let capabilities = [
            (
                tr!("provider_page.cap_model_discovery"),
                provider.supports_model_discovery(),
            ),
            (
                tr!("provider_page.cap_fork"),
                provider.supports_conversation_fork(),
            ),
            (
                tr!("provider_page.cap_usage_history"),
                provider.supports_usage_history(),
            ),
            (tr!("provider_page.cap_quota"), true),
            (tr!("provider_page.cap_mcp"), provider.supports_mcp()),
            (
                tr!("provider_page.cap_computer_use"),
                provider.supports_computer_use(),
            ),
        ];

        let mut cap_pills = div().mt(px(10.0)).flex().flex_wrap().gap(px(6.0));
        for (label, supported) in capabilities {
            cap_pills = cap_pills.child(
                div()
                    .px(px(8.0))
                    .py(px(4.0))
                    .rounded(tokens::radius::sm())
                    .border_1()
                    .border_color(theme.border)
                    .bg(if supported {
                        theme.overlay
                    } else {
                        theme.surface
                    })
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .text_size(tokens::font::caption())
                    .text_color(if supported {
                        theme.text
                    } else {
                        theme.text_tertiary
                    })
                    .child(icon(
                        if supported {
                            "icons/check.svg"
                        } else {
                            "icons/x.svg"
                        },
                        10.0,
                        if supported {
                            theme.success
                        } else {
                            theme.text_ghost
                        },
                    ))
                    .child(SharedString::from(label)),
            );
        }

        let mut caps_card = section_card(theme)
            .child(
                div()
                    .text_size(tokens::font::headline())
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.text)
                    .child(tr!("provider_page.capabilities_title")),
            )
            .child(cap_pills);

        if let Some(config_dir) = config_dir {
            let reveal_target = PathBuf::from(&config_dir);
            let copy_val = config_dir.clone();
            let copy_key = format!("provider-cfg-dir-{}", provider.id());
            let copied = self.control_was_copied(&copy_key);

            caps_card = caps_card.child(
                div()
                    .mt(px(14.0))
                    .pt(px(12.0))
                    .border_t_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .flex_none()
                            .text_size(tokens::font::subhead())
                            .text_color(theme.text_tertiary)
                            .child(tr!("provider_page.config_dir_label")),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(crate::md::render::MONO_FAMILY)
                            .text_size(tokens::font::subhead())
                            .text_color(theme.text)
                            .child(SharedString::from(config_dir)),
                    )
                    .child(
                        outlined_icon_button(
                            SharedString::from(format!("copy-cfg-{}", provider.id())),
                            ButtonSize::Sm,
                            false,
                            theme,
                        )
                        .tooltip(if copied {
                            tr!("common.copied")
                        } else {
                            tr!("common.copy")
                        })
                        .child(icon(
                            if copied {
                                "icons/check.svg"
                            } else {
                                "icons/copy.svg"
                            },
                            tokens::size::ICON_XS,
                            theme.text_secondary,
                        ))
                        .on_activation(cx, move |this, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_val.clone()));
                            this.show_control_copied(&copy_key, cx);
                        }),
                    )
                    .map(|row| {
                        let path = reveal_target;
                        row.child(
                            outlined_icon_button(
                                SharedString::from(format!("reveal-cfg-{}", provider.id())),
                                ButtonSize::Sm,
                                false,
                                theme,
                            )
                            .tooltip(tr!("provider_page.reveal_in_finder"))
                            .child(icon(
                                "icons/folder-open.svg",
                                tokens::size::ICON_XS,
                                theme.text_secondary,
                            ))
                            .on_activation(cx, move |this, _, cx| {
                                this.show_provider_location(&path, true, cx);
                            }),
                        )
                    }),
            );
        }

        div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(install_card)
            .child(path_card)
            .child(caps_card)
            .into_any_element()
    }

    // ── Section 2: Models (+ Agent Presets for DeepSeek) ───────────────────

    fn render_provider_models_detail(
        &self,
        provider: ProviderKind,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let probe = self.provider_probe(provider);
        let models = probe.map(|p| p.models.as_slice()).unwrap_or(&[]);
        let presets = probe.map(|p| p.agent_presets.as_slice()).unwrap_or(&[]);
        let refreshing = self.server.provider_actions.get(&provider)
            == Some(&ProviderAction::RefreshModels)
            || self
                .server
                .provider_model_discoveries_pending
                .contains_key(&provider);
        let can_refresh = self.provider_action_available(provider, ProviderAction::RefreshModels);

        let query: &str = &self.provider_page.filter_query;
        let items = self.sync_detail_list_cache(provider, ProviderSection::Models, || {
            model_list_items(provider, models, query, !presets.is_empty())
        });

        let refresh_btn = button(
            SharedString::from(format!("provider-models-refresh-{}", provider.id())),
            ButtonVariant::Secondary,
            ButtonSize::Md,
            !can_refresh,
            theme,
        )
        .accessibility_label(tr!("models.refresh"))
        .child(if refreshing {
            spinner(tokens::size::ICON_SM, theme.text_secondary).into_any_element()
        } else {
            icon(
                "icons/rotate-cw.svg",
                tokens::size::ICON_SM,
                theme.text_secondary,
            )
            .into_any_element()
        })
        .child(if refreshing {
            tr!("models.refreshing")
        } else {
            tr!("models.refresh")
        })
        .when(can_refresh, |el| {
            el.on_activation(cx, move |this, _, cx| {
                this.run_provider_action(provider, ProviderAction::RefreshModels, cx);
            })
        });

        let toolbar = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(self.provider_page.filter_field("provider-models-filter"))
            .child(div().flex_1())
            .when(provider.supports_model_discovery(), |row| {
                row.child(refresh_btn)
            });

        self.render_virtualized_detail_shell(toolbar, items, provider, ProviderSection::Models, cx)
    }

    fn render_agent_presets(&self, provider: ProviderKind, theme: &Theme) -> AnyElement {
        let Some(probe) = self.provider_probe(provider) else {
            return div().into_any_element();
        };
        let presets = &probe.agent_presets;
        let mut preset_rows = div().mt(px(10.0)).flex().flex_col();
        for (idx, preset) in presets.iter().enumerate() {
            preset_rows = preset_rows.child(
                div()
                    .py(px(9.0))
                    .when(idx + 1 != presets.len(), |el| {
                        el.border_b_1().border_color(theme.border)
                    })
                    .flex()
                    .items_start()
                    .justify_between()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .text_size(tokens::font::subhead())
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme.text)
                                            .child(SharedString::from(preset.display_name())),
                                    )
                                    .child(mono_badge(&preset.id, theme))
                                    .when(preset.is_default, |row| {
                                        row.child(status_pill(
                                            tr!("provider_page.default_badge"),
                                            theme.accent,
                                            theme,
                                        ))
                                    }),
                            )
                            .when_some(preset.display_description(), |col, desc| {
                                col.child(
                                    div()
                                        .mt(px(3.0))
                                        .text_size(tokens::font::caption())
                                        .text_color(theme.text_secondary)
                                        .whitespace_normal()
                                        .child(SharedString::from(desc)),
                                )
                            }),
                    ),
            );
        }
        div()
            .w_full()
            .max_w(px(PROVIDER_DETAIL_MAX_WIDTH))
            .mx_auto()
            .pb(px(14.0))
            .child(
                section_card(theme)
                    .child(
                        div()
                            .text_size(tokens::font::headline())
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child(tr!("provider_page.agent_presets_title")),
                    )
                    .child(preset_rows),
            )
            .into_any_element()
    }

    fn render_model_row(
        &self,
        provider: ProviderKind,
        model: &ProviderModel,
        group_title: Option<SharedString>,
        group_size: usize,
        is_favorite: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        use gpui_component::{
            Sizable as _,
            button::{Toggle, ToggleVariants as _},
        };
        let mut card = div();
        if let Some(title) = group_title {
            card = card.child(
                div()
                    .pt(px(10.0))
                    .mb(px(8.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(tokens::font::subhead())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(tokens::font::caption())
                            .text_color(theme.text_tertiary)
                            .child(SharedString::from(group_size.to_string())),
                    ),
            );
        }

        let model_id_for_fav = model.id.clone();

        let mut pills = div().mt(px(4.0)).flex().flex_wrap().gap(px(5.0));
        let mut has_pills = false;
        if !model.reasoning_efforts.is_empty() {
            has_pills = true;
            let efforts = model
                .reasoning_efforts
                .iter()
                .map(|e| e.label.as_str())
                .collect::<Vec<_>>()
                .join(" · ");
            pills = pills.child(subtle_pill(
                format!("{}: {efforts}", tr!("provider_page.reasoning_label")),
                theme,
            ));
        }
        if !model.service_tiers.is_empty() {
            has_pills = true;
            let tiers = model
                .service_tiers
                .iter()
                .map(|t| t.label.as_str())
                .collect::<Vec<_>>()
                .join(" · ");
            pills = pills.child(subtle_pill(tiers, theme));
        }
        if !model.context_windows.is_empty() {
            has_pills = true;
            let windows = model
                .context_windows
                .iter()
                .map(|w| w.label.as_str())
                .collect::<Vec<_>>()
                .join(" · ");
            pills = pills.child(subtle_pill(windows, theme));
        }

        let action = if is_favorite {
            tr!("provider_page.unfavorite_model")
        } else {
            tr!("provider_page.favorite_model")
        };
        card.child(
            div()
                .py(px(10.0))
                .flex()
                .items_start()
                .gap(px(10.0))
                .child(
                    Toggle::new(SharedString::from(format!(
                        "provider-model-fav-{}-{}-{}",
                        provider.id(),
                        model.sub_provider.as_deref().unwrap_or_default(),
                        model.id
                    )))
                    .ghost()
                    .small()
                    .checked(is_favorite)
                    .mt(px(1.0))
                    .size(tokens::size::control_sm())
                    .p_0()
                    .flex_none()
                    .tooltip(format!("{action} · {}", model.name))
                    .child(icon(
                        if is_favorite {
                            "icons/star-filled.svg"
                        } else {
                            "icons/star.svg"
                        },
                        tokens::size::ICON_SM,
                        if is_favorite {
                            theme.favorite
                        } else {
                            theme.text_tertiary
                        },
                    ))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_favorite_model(provider, model_id_for_fav.clone(), cx);
                    })),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(px(6.0))
                                .child(model_brand_mark(
                                    provider,
                                    Some(&model.id),
                                    Some(&model.name),
                                    model.sub_provider.as_deref(),
                                    14.0,
                                    1.0,
                                    theme,
                                ))
                                .child(
                                    div()
                                        .text_size(tokens::font::subhead())
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .child(SharedString::from(model.name.clone())),
                                )
                                .child(mono_badge(&model.id, theme))
                                .when(model.is_default, |row| {
                                    row.child(status_pill(
                                        tr!("provider_page.default_badge"),
                                        theme.accent,
                                        theme,
                                    ))
                                }),
                        )
                        .when(has_pills, |col| col.child(pills)),
                ),
        )
    }

    // ── Section 3: Built-in & Custom Slash Commands ────────────────────────

    fn merged_commands_key(&self, provider: ProviderKind) -> MergedCommandsKey {
        MergedCommandsKey {
            provider,
            inspection_generation: self
                .provider_page
                .inspection_generation
                .get(&provider)
                .copied()
                .unwrap_or(0),
            reported_generation: self.server.provider_reported_commands_generation,
            selected_session: self.server.state.selected_session,
            selected_project: self.server.state.selected_project,
            context: self.current_inspection_context(provider),
        }
    }

    fn cached_merged_provider_commands(
        &self,
        provider: ProviderKind,
        snapshot: &ProviderInspectSnapshot,
    ) -> Rc<Vec<SlashCommand>> {
        let key = self.merged_commands_key(provider);
        if let Some(cache) = self.provider_page.merged_commands_cache.borrow().as_ref()
            && cache.key == key
        {
            return Rc::clone(&cache.commands);
        }
        let reported = self.reported_commands_for_provider(provider);
        let merged =
            crate::composer_complete::merge_reported_commands(&snapshot.commands, &reported);
        let filtered = Rc::new(
            merged
                .into_iter()
                .filter(|cmd| cmd.scope != CommandScope::Skill)
                .collect::<Vec<_>>(),
        );
        *self.provider_page.merged_commands_cache.borrow_mut() = Some(MergedCommandsCache {
            key,
            commands: Rc::clone(&filtered),
        });
        filtered
    }

    fn sync_detail_list_cache(
        &self,
        provider: ProviderKind,
        section: ProviderSection,
        build: impl FnOnce() -> Vec<DetailListItem>,
    ) -> Rc<Vec<DetailListItem>> {
        let query = self.provider_page.filter_query.clone();
        let key = if section == ProviderSection::Models {
            DetailListKey::Models { provider, query }
        } else {
            DetailListKey::Inspection {
                source: self.merged_commands_key(provider),
                section,
                query,
            }
        };
        self.provider_page.cached_detail_items(key, build)
    }

    fn render_virtualized_detail_shell(
        &self,
        toolbar: Div,
        items: Rc<Vec<DetailListItem>>,
        provider: ProviderKind,
        section: ProviderSection,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let entity = cx.entity().downgrade();
        // Favorites can change without a discovery. Snapshot them once per frame
        // so toggling a star never rebuilds or resets the filtered list.
        let mut favorites = HashSet::new();
        if section == ProviderSection::Models {
            favorites.extend(
                self.device
                    .read()
                    .favorite_models
                    .iter()
                    .filter(|fav| fav.provider == provider)
                    .map(|fav| fav.model.clone()),
            );
        }
        div()
            .size_full()
            .flex()
            .flex_col()
            .min_h_0()
            .child(
                div()
                    .flex_none()
                    .w_full()
                    .px(px(24.0))
                    .pt(px(18.0))
                    .pb(px(14.0))
                    .child(
                        div()
                            .w_full()
                            .max_w(px(PROVIDER_DETAIL_MAX_WIDTH))
                            .mx_auto()
                            .child(toolbar),
                    ),
            )
            .child(
                self.provider_page
                    .detail_list(section, items, move |item, is_last_item, cx| {
                        entity
                            .upgrade()
                            .map(|entity| {
                                entity.update(cx, |this, cx| {
                                    this.render_detail_list_item(
                                        provider,
                                        section,
                                        item,
                                        is_last_item,
                                        &favorites,
                                        cx,
                                    )
                                })
                            })
                            .unwrap_or_else(|| div().into_any_element())
                    }),
            )
            .into_any_element()
    }

    fn render_virtualized_empty_shell(&self, toolbar: Div, body: AnyElement) -> AnyElement {
        div()
            .size_full()
            .px(px(24.0))
            .pt(px(18.0))
            .pb(px(36.0))
            .child(
                div()
                    .w_full()
                    .max_w(px(PROVIDER_DETAIL_MAX_WIDTH))
                    .mx_auto()
                    .flex()
                    .flex_col()
                    .gap(px(14.0))
                    .child(toolbar)
                    .child(body),
            )
            .into_any_element()
    }

    fn render_detail_list_item(
        &self,
        provider: ProviderKind,
        section: ProviderSection,
        item: DetailListItem,
        is_last_item: bool,
        favorites: &HashSet<String>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::current(cx);
        let content: AnyElement = match item {
            DetailListItem::Presets => self.render_agent_presets(provider, &theme),
            DetailListItem::Model {
                model_index,
                group_index,
                group_size,
                group_title,
            } => {
                let Some(model) = self
                    .provider_probe(provider)
                    .and_then(|probe| probe.models.get(model_index))
                else {
                    return div().into_any_element();
                };
                let inner = self.render_model_row(
                    provider,
                    model,
                    group_title,
                    group_size,
                    favorites.contains(&model.id),
                    &theme,
                    cx,
                );
                virtual_card_row(group_index, group_size, &theme, inner)
                    .when(group_index + 1 == group_size && !is_last_item, |el| {
                        el.mb(px(14.0))
                    })
                    .into_any_element()
            }
            DetailListItem::Banner(text) => div()
                .w_full()
                .max_w(px(PROVIDER_DETAIL_MAX_WIDTH))
                .mx_auto()
                .pb(px(14.0))
                .child(info_banner(text, &theme))
                .into_any_element(),
            DetailListItem::Empty { title, hint } => div()
                .w_full()
                .max_w(px(PROVIDER_DETAIL_MAX_WIDTH))
                .mx_auto()
                .child(empty_state_card(title, hint, &theme))
                .into_any_element(),
            DetailListItem::Command {
                filtered_index,
                total,
                command_index,
                description,
            } => {
                let Some(snapshot) = self.current_inspection_snapshot(provider) else {
                    return div().into_any_element();
                };
                let commands = self.cached_merged_provider_commands(provider, snapshot);
                let Some(cmd) = commands.get(command_index) else {
                    return div().into_any_element();
                };
                self.render_command_row(
                    provider,
                    filtered_index,
                    total,
                    cmd,
                    description,
                    &theme,
                    cx,
                )
            }
            DetailListItem::Skill {
                filtered_index,
                total,
                skill_index,
            } => {
                let Some(skill) = self
                    .current_inspection_snapshot(provider)
                    .and_then(|snapshot| snapshot.skills.get(skill_index))
                else {
                    return div().into_any_element();
                };
                self.render_skill_row(provider, filtered_index, total, skill, &theme, cx)
            }
            DetailListItem::Mcp {
                filtered_index,
                total,
                server_index,
            } => {
                let Some(server) = self
                    .current_inspection_snapshot(provider)
                    .and_then(|snapshot| snapshot.mcp_servers.get(server_index))
                else {
                    return div().into_any_element();
                };
                self.render_mcp_row(provider, filtered_index, total, server, &theme, cx)
            }
            DetailListItem::Dirs => {
                let Some(snapshot) = self.current_inspection_snapshot(provider) else {
                    return div().into_any_element();
                };
                let card = match section {
                    ProviderSection::Commands if !snapshot.command_dirs.is_empty() => {
                        Some(self.render_directories_card(
                            tr!("provider_page.command_dirs_title"),
                            &snapshot.command_dirs,
                            "cmd-dir",
                            &theme,
                            cx,
                        ))
                    }
                    ProviderSection::Skills if !snapshot.skill_dirs.is_empty() => {
                        Some(self.render_directories_card(
                            tr!("provider_page.skill_dirs_title"),
                            &snapshot.skill_dirs,
                            "skill-dir",
                            &theme,
                            cx,
                        ))
                    }
                    ProviderSection::Mcp if !snapshot.mcp_config_paths.is_empty() => {
                        Some(self.render_directories_card(
                            tr!("provider_page.mcp_config_files_title"),
                            &snapshot.mcp_config_paths,
                            "mcp-cfg",
                            &theme,
                            cx,
                        ))
                    }
                    _ => None,
                };
                let Some(card) = card else {
                    return div().into_any_element();
                };
                div()
                    .w_full()
                    .max_w(px(PROVIDER_DETAIL_MAX_WIDTH))
                    .mx_auto()
                    .pt(px(14.0))
                    .child(card)
                    .into_any_element()
            }
        };

        div()
            .w_full()
            .px(px(24.0))
            .when(is_last_item, |el| el.pb(px(36.0)))
            .child(content)
            .into_any_element()
    }

    fn render_command_row(
        &self,
        provider: ProviderKind,
        idx: usize,
        total: usize,
        cmd: &SlashCommand,
        description: String,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let slash_text = format!("/{}", cmd.name);
        let is_bridged =
            cmd.scope == CommandScope::Builtin && cmd.template.is_none() && cmd.bridged;
        let (tag_label, tag_is_accent) = if cmd.scope == CommandScope::Launcher {
            (cmd.scope.label(), true)
        } else if is_bridged {
            (tr!("provider_page.cmd_mode_bridged"), true)
        } else {
            (cmd.scope.label(), false)
        };

        let insert_text = slash_text.clone();
        let copy_text = slash_text.clone();
        let copy_key = format!("cmd-copy-{}-{}-{}", provider.id(), idx, cmd.name);
        let copied = self.control_was_copied(&copy_key);

        let inner = div()
            .py(px(10.0))
            .flex()
            .items_start()
            .gap(px(12.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .font_family(crate::md::render::MONO_FAMILY)
                                    .text_size(tokens::font::subhead())
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .child(SharedString::from(slash_text)),
                            )
                            .when_some(cmd.argument_hint.clone(), |row, hint| {
                                row.child(
                                    div()
                                        .font_family(crate::md::render::MONO_FAMILY)
                                        .text_size(tokens::font::caption())
                                        .text_color(theme.text_tertiary)
                                        .child(SharedString::from(hint)),
                                )
                            })
                            .child(if tag_is_accent {
                                status_pill(tag_label, theme.accent, theme)
                            } else {
                                subtle_pill(tag_label, theme)
                            }),
                    )
                    .when(!description.is_empty(), |col| {
                        col.child(
                            div()
                                .mt(px(4.0))
                                .text_size(tokens::font::caption())
                                .line_height(sp(16.0))
                                .text_color(theme.text_secondary)
                                .whitespace_normal()
                                .child(SharedString::from(description)),
                        )
                    }),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        button(
                            SharedString::from(format!(
                                "use-cmd-{}-{}-{}",
                                provider.id(),
                                idx,
                                cmd.name
                            )),
                            ButtonVariant::Secondary,
                            ButtonSize::Sm,
                            false,
                            theme,
                        )
                        .accessibility_label(tr!("provider_page.use_command"))
                        .tooltip(tr!("provider_page.insert_in_composer"))
                        .child(icon(
                            "icons/corner-down-right.svg",
                            tokens::size::ICON_XS,
                            theme.text_secondary,
                        ))
                        .child(tr!("provider_page.use_command"))
                        .on_activation(cx, move |this, window, cx| {
                            this.insert_slash_in_composer(
                                provider,
                                insert_text.clone(),
                                window,
                                cx,
                            );
                        }),
                    )
                    .child(
                        outlined_icon_button(
                            SharedString::from(format!(
                                "copy-cmd-{}-{}-{}",
                                provider.id(),
                                idx,
                                cmd.name
                            )),
                            ButtonSize::Sm,
                            false,
                            theme,
                        )
                        .tooltip(if copied {
                            tr!("common.copied")
                        } else {
                            tr!("common.copy")
                        })
                        .child(icon(
                            if copied {
                                "icons/check.svg"
                            } else {
                                "icons/copy.svg"
                            },
                            tokens::size::ICON_XS,
                            theme.text_secondary,
                        ))
                        .on_activation(cx, move |this, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                            this.show_control_copied(&copy_key, cx);
                        }),
                    ),
            );
        virtual_card_row(idx, total, theme, inner).into_any_element()
    }

    fn render_provider_commands_detail(
        &self,
        provider: ProviderKind,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let pending = self.is_inspection_pending(provider);
        let snapshot = self.current_inspection_snapshot(provider);

        let refresh_btn = button(
            SharedString::from(format!("provider-commands-refresh-{}", provider.id())),
            ButtonVariant::Secondary,
            ButtonSize::Md,
            pending,
            theme,
        )
        .child(if pending {
            spinner(tokens::size::ICON_SM, theme.text_secondary).into_any_element()
        } else {
            icon(
                "icons/rotate-cw.svg",
                tokens::size::ICON_SM,
                theme.text_secondary,
            )
            .into_any_element()
        })
        .accessibility_label(tr!("common.refresh"))
        .child(tr!("common.refresh"))
        .when(!pending, |el| {
            el.on_activation(cx, move |this, _, cx| {
                this.invalidate_composer_sources(cx);
                this.ensure_provider_inspection(provider, true, cx);
            })
        });

        let toolbar = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(self.provider_page.filter_field("provider-commands-filter"))
            .child(div().flex_1())
            .child(refresh_btn);

        let Some(snapshot) = snapshot else {
            let body = if pending {
                inspection_skeleton(theme).into_any_element()
            } else {
                inspection_error_card(provider, self.current_inspection_error(provider), theme, cx)
                    .into_any_element()
            };
            return self.render_virtualized_empty_shell(toolbar, body);
        };

        let query: &str = &self.provider_page.filter_query;
        let all_commands = self.cached_merged_provider_commands(provider, snapshot);
        let items = self.sync_detail_list_cache(provider, ProviderSection::Commands, || {
            let mut rows = Vec::new();
            let has_platform_builtins = all_commands
                .iter()
                .any(|cmd| cmd.scope == CommandScope::Builtin);
            if snapshot.commands_session_scoped && !has_platform_builtins {
                rows.push(DetailListItem::Banner(tr!(
                    "provider_page.commands_session_scoped_note",
                    provider = provider.display_name()
                )));
            }
            let matched: Vec<(usize, String)> = all_commands
                .iter()
                .enumerate()
                .filter_map(|(command_index, cmd)| {
                    let description = crate::composer_complete::localized_command_description(cmd);
                    let matches = query.is_empty()
                        || cmd.name.to_ascii_lowercase().contains(query)
                        || description.to_ascii_lowercase().contains(query);
                    matches.then_some((command_index, description))
                })
                .collect();
            if matched.is_empty() {
                rows.push(DetailListItem::Empty {
                    title: tr!("provider_page.no_commands"),
                    hint: tr!("provider_page.no_filter_matches_hint"),
                });
            } else {
                let total = matched.len();
                for (filtered_index, (command_index, description)) in
                    matched.into_iter().enumerate()
                {
                    rows.push(DetailListItem::Command {
                        filtered_index,
                        total,
                        command_index,
                        description,
                    });
                }
            }
            if !snapshot.command_dirs.is_empty() {
                rows.push(DetailListItem::Dirs);
            }
            rows
        });
        self.render_virtualized_detail_shell(
            toolbar,
            items,
            provider,
            ProviderSection::Commands,
            cx,
        )
    }

    // ── Section 4: Usage (Claude, Codex, Antigravity) ──────────────────────

    fn render_provider_usage_detail(
        &self,
        provider: ProviderKind,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> (Option<AnyElement>, AnyElement) {
        let Some(usage_provider) = usage_provider_for(provider) else {
            return (
                None,
                empty_state_card(
                    tr!("provider_page.usage_unsupported"),
                    tr!("provider_page.usage_unsupported_hint"),
                    theme,
                )
                .into_any_element(),
            );
        };

        let pending = self.server.usage_history_pending_for.is_some();
        let window_selector = super::settings::choice_menu(
            button(
                "provider-usage-window",
                ButtonVariant::Secondary,
                ButtonSize::Md,
                false,
                theme,
            )
            .w(px(124.0)),
            tr!("settings.usage"),
            self.usage_window,
            &WINDOW_CHOICES,
            window_choice_label,
            cx,
            |this, window, _, cx| this.set_usage_window_from_provider(window, cx),
        );

        let metric = self.usage_metric;
        let metric_toggle = segmented::control(
            "provider-usage-metric",
            match metric {
                UsageMetric::Cost => 0,
                UsageMetric::Tokens => 1,
            },
            true,
            [tr!("usage.cost_upper"), tr!("usage.tokens_upper")],
            cx,
            |this, idx, _, cx| {
                let option = if idx == 0 {
                    UsageMetric::Cost
                } else {
                    UsageMetric::Tokens
                };
                if this.usage_metric != option {
                    this.usage_metric = option;
                    cx.notify();
                }
            },
        );

        let refresh_btn = button(
            "provider-usage-refresh",
            ButtonVariant::Secondary,
            ButtonSize::Md,
            pending,
            theme,
        )
        .child(if pending {
            spinner(tokens::size::ICON_SM, theme.text_secondary).into_any_element()
        } else {
            icon(
                "icons/rotate-cw.svg",
                tokens::size::ICON_SM,
                theme.text_secondary,
            )
            .into_any_element()
        })
        .accessibility_label(tr!("common.refresh"))
        .child(tr!("common.refresh"))
        .when(!pending, |el| {
            el.on_activation(cx, |this, _, cx| {
                this.ensure_usage_history(true, cx);
            })
        });

        let open_dashboard_btn = button(
            "provider-usage-open-dashboard",
            ButtonVariant::Ghost,
            ButtonSize::Md,
            false,
            theme,
        )
        .label(tr!("provider_page.open_full_usage"))
        .child(icon(
            "icons/arrow-up-right.svg",
            tokens::size::ICON_XS,
            theme.text_tertiary,
        ))
        .on_activation(cx, |this, window, cx| {
            this.open_dashboard(AppPage::Usage, window, cx);
        });

        let header_actions = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .child(metric_toggle)
            .child(window_selector)
            .child(refresh_btn)
            .child(open_dashboard_btn)
            .into_any_element();

        let mut content = div().flex().flex_col().gap(px(14.0));

        let Some(history) = self
            .server
            .usage_history
            .as_ref()
            .filter(|h| !matches!(h.window, UsageWindow::Months(_)))
        else {
            let body = if pending {
                inspection_skeleton(theme)
            } else {
                section_card(theme)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(12.0))
                            .child(div().flex_1().min_w_0().child(
                                gpui_component::alert::Alert::error(
                                    "provider-usage-error",
                                    SharedString::from(tr!("provider_page.usage_load_failed")),
                                ),
                            ))
                            .child(
                                button(
                                    SharedString::from(format!(
                                        "provider-usage-retry-{}",
                                        provider.id()
                                    )),
                                    ButtonVariant::Secondary,
                                    ButtonSize::Sm,
                                    false,
                                    theme,
                                )
                                .label(tr!("provider_page.retry"))
                                .on_activation(
                                    cx,
                                    |this, _, cx| {
                                        this.ensure_usage_history(true, cx);
                                    },
                                ),
                            ),
                    )
                    .into_any_element()
            };
            return (Some(header_actions), content.child(body).into_any_element());
        };

        content = content.child(self.render_single_provider_usage_body(
            provider,
            usage_provider,
            history,
            metric,
            theme,
        ));
        (Some(header_actions), content.into_any_element())
    }

    fn set_usage_window_from_provider(&mut self, window: UsageWindow, cx: &mut Context<Self>) {
        self.set_usage_window(window, cx);
    }

    fn render_single_provider_usage_body(
        &self,
        provider: ProviderKind,
        usage_provider: UsageProvider,
        history: &UsageHistory,
        metric: UsageMetric,
        theme: &Theme,
    ) -> Div {
        let color = usage_provider_color(theme, provider);
        let slice = history
            .providers
            .iter()
            .find(|p| p.provider == usage_provider);
        let total_cost = slice.map_or(0.0, |p| p.cost_usd);
        let total_tokens = slice.map_or(0, |p| p.total_tokens);
        let cost_share = slice.map_or(0.0, |p| p.cost_share);
        let token_share = slice.map_or(0.0, |p| p.token_share);

        let days = crate::usage_history::enumerate_days(history.since_day, history.until_day);
        let daily_values: Vec<(chrono::NaiveDate, f64)> = days
            .iter()
            .map(|&day| {
                let value = history
                    .day(day)
                    .map(|slice| {
                        let d = slice.provider(usage_provider);
                        match metric {
                            UsageMetric::Cost => d.cost_usd,
                            UsageMetric::Tokens => d.total_tokens as f64,
                        }
                    })
                    .unwrap_or(0.0);
                (day, value)
            })
            .collect();
        let active_days = daily_values.iter().filter(|(_, v)| *v > 0.0).count();
        let peak_day = daily_values.iter().map(|(_, v)| *v).fold(0.0_f64, f64::max);

        // Summary KPI strip
        let kpis = div()
            .flex()
            .flex_wrap()
            .gap(px(12.0))
            .child(kpi_card(
                tr!("usage.raw_token_cost"),
                format!("{}*", format_usd(total_cost)),
                tr!("usage.percent_of_cost", share = format_percent(cost_share)),
                theme,
            ))
            .child(kpi_card(
                tr!("usage.processed_tokens"),
                format_tokens_compact(total_tokens as f64),
                tr!(
                    "usage.token_share",
                    share = format_percent(token_share),
                    cost = format_usd(total_cost)
                ),
                theme,
            ))
            .child(kpi_card(
                tr!("provider_page.active_days_label"),
                format!("{active_days} / {}", days.len()),
                tr!(
                    "usage.range",
                    start = format_day_short(history.since_day),
                    end = format_day_short(history.until_day)
                ),
                theme,
            ));

        // Daily bar chart card
        let mut bars = div()
            .mt(px(12.0))
            .h(px(120.0))
            .w_full()
            .flex()
            .items_end()
            .gap(px(2.0));
        for (day, val) in &daily_values {
            let ratio = if peak_day > 0.0 {
                (*val / peak_day).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let height_px = if *val > 0.0 {
                (ratio as f32 * 110.0).max(4.0)
            } else {
                2.0
            };
            let formatted = match metric {
                UsageMetric::Cost => format_usd(*val),
                UsageMetric::Tokens => format_tokens_compact(*val),
            };
            let day_label =
                SharedString::from(format!("{}: {}", format_day_short(*day), formatted));
            bars = bars.child(
                div()
                    .id(SharedString::from(format!(
                        "provider-usage-bar-{}-{day}",
                        provider.id()
                    )))
                    .tab_index(0)
                    .role(gpui::Role::Image)
                    .aria_label(day_label.clone())
                    .flex_1()
                    .min_w(px(2.0))
                    .h(px(height_px))
                    .rounded_t(px(2.0))
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .focus_visible(|s| s.border_color(theme.accent))
                    .bg(if *val > 0.0 { color } else { theme.overlay })
                    .tooltip(Tooltip::text(day_label)),
            );
        }

        let chart_card = section_card(theme)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(tokens::font::headline())
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child(match metric {
                                UsageMetric::Cost => tr!("usage.daily_cost"),
                                UsageMetric::Tokens => tr!("usage.daily_processed_tokens"),
                            }),
                    )
                    .child(
                        div()
                            .text_size(tokens::font::caption())
                            .text_color(theme.text_tertiary)
                            .child(SharedString::from(format!(
                                "{} – {}",
                                format_day_short(history.since_day),
                                format_day_short(history.until_day)
                            ))),
                    ),
            )
            .child(bars);

        // Models breakdown for this provider
        let mut provider_models: Vec<_> = history
            .models
            .iter()
            .filter(|m| m.provider == usage_provider)
            .collect();
        if metric == UsageMetric::Tokens {
            provider_models.sort_by(|a, b| b.total_tokens.cmp(&a.total_tokens));
        }
        let max_model_val = provider_models
            .iter()
            .map(|m| match metric {
                UsageMetric::Cost => m.cost_usd,
                UsageMetric::Tokens => m.total_tokens as f64,
            })
            .fold(0.0_f64, f64::max);

        let mut models_card = section_card(theme).child(
            div()
                .text_size(tokens::font::headline())
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text)
                .child(tr!("usage.model")),
        );
        if provider_models.is_empty() {
            models_card = models_card.child(
                div()
                    .mt(px(10.0))
                    .text_size(tokens::font::subhead())
                    .text_color(theme.text_tertiary)
                    .child(tr!("usage.no_activity_window")),
            );
        } else {
            let mut rows = div().mt(px(10.0)).flex().flex_col().gap(px(10.0));
            for (idx, m) in provider_models.into_iter().enumerate() {
                let value = match metric {
                    UsageMetric::Cost => m.cost_usd,
                    UsageMetric::Tokens => m.total_tokens as f64,
                };
                let ratio = if max_model_val > 0.0 {
                    (value / max_model_val).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                rows = rows.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(12.0))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .font_family(crate::md::render::MONO_FAMILY)
                                        .text_size(tokens::font::subhead())
                                        .text_color(theme.text)
                                        .child(SharedString::from(m.model.clone())),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .text_size(tokens::font::subhead())
                                        .text_color(theme.text_secondary)
                                        .child(SharedString::from(format!(
                                            "{}  ·  {}",
                                            format_usd(m.cost_usd),
                                            format_tokens_compact(m.total_tokens as f64)
                                        ))),
                                ),
                        )
                        .child(
                            gpui_component::progress::Progress::new(("provider-model-share", idx))
                                .accessibility_label(m.model.clone())
                                .value((ratio as f32 * 100.0).clamp(0.0, 100.0))
                                .color(color)
                                .h(px(4.0)),
                        ),
                );
            }
            models_card = models_card.child(rows);
        }

        // Top projects for this provider
        let mut provider_projects: Vec<_> = history
            .projects
            .iter()
            .filter_map(|p| {
                let pd = p.provider(usage_provider);
                (pd.total_tokens > 0 || pd.cost_usd > 0.0).then_some((p, pd))
            })
            .collect();
        provider_projects.sort_by(|a, b| match metric {
            UsageMetric::Cost => b.1.cost_usd.total_cmp(&a.1.cost_usd),
            UsageMetric::Tokens => b.1.total_tokens.cmp(&a.1.total_tokens),
        });
        provider_projects.truncate(10);

        let mut projects_card = section_card(theme).child(
            div()
                .text_size(tokens::font::headline())
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text)
                .child(tr!("usage.by_project")),
        );
        if provider_projects.is_empty() {
            projects_card = projects_card.child(
                div()
                    .mt(px(10.0))
                    .text_size(tokens::font::subhead())
                    .text_color(theme.text_tertiary)
                    .child(tr!("usage.no_activity_window")),
            );
        } else {
            let mut rows = div().mt(px(8.0)).flex().flex_col();
            let count = provider_projects.len();
            for (idx, (proj, pd)) in provider_projects.into_iter().enumerate() {
                let label = if proj.path.is_empty() {
                    tr!("usage.other_sessions")
                } else {
                    abbreviate_home_path(
                        Path::new(&proj.path),
                        self.server.home_directory.as_deref(),
                    )
                };
                rows = rows.child(
                    div()
                        .py(px(8.0))
                        .when(idx + 1 != count, |el| {
                            el.border_b_1().border_color(theme.border)
                        })
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(tokens::font::subhead())
                                .text_color(theme.text)
                                .child(SharedString::from(label)),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_size(tokens::font::subhead())
                                .text_color(theme.text_secondary)
                                .child(SharedString::from(format!(
                                    "{}  ·  {}",
                                    format_usd(pd.cost_usd),
                                    format_tokens_compact(pd.total_tokens as f64)
                                ))),
                        ),
                );
            }
            projects_card = projects_card.child(rows);
        }

        div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(kpis)
            .child(chart_card)
            .child(models_card)
            .child(projects_card)
            .child(
                div()
                    .text_size(tokens::font::caption())
                    .text_color(theme.text_tertiary)
                    .child(SharedString::from(tr!(
                        "usage.scan_summary",
                        scanned = format_count(history.scanned_files as u64),
                        skipped = format_count(history.skipped_files as u64),
                        records = format_count(history.records),
                        seconds = format!("{:.1}", history.scan_duration.as_secs_f64())
                    ))),
            )
    }

    // ── Section 5: Quota (reuses QuotaPlot + range controls for this provider)

    fn render_provider_quota_detail(
        &self,
        provider: ProviderKind,
        window: &Window,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> (Option<AnyElement>, AnyElement) {
        let open_dashboard_btn = button(
            "provider-quota-open-dashboard",
            ButtonVariant::Ghost,
            ButtonSize::Md,
            false,
            theme,
        )
        .label(tr!("provider_page.open_full_quota"))
        .child(icon(
            "icons/arrow-up-right.svg",
            tokens::size::ICON_XS,
            theme.text_tertiary,
        ))
        .on_activation(cx, |this, window, cx| {
            this.open_dashboard(AppPage::Quota, window, cx);
        });

        (
            Some(open_dashboard_btn.into_any_element()),
            self.render_quota_provider_body(provider, false, window, cx)
                .into_any_element(),
        )
    }

    // ── Section 6: Skills (platform-recognized skills) ─────────────────────

    fn render_skill_row(
        &self,
        provider: ProviderKind,
        idx: usize,
        total: usize,
        skill: &ProviderSkillInfo,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let insert_text = skill.slash_invocation.clone();
        let copy_text = skill.slash_invocation.clone();
        let copy_key = format!("skill-copy-{}-{}-{}", provider.id(), idx, skill.name);
        let copied = self.control_was_copied(&copy_key);
        let reveal_path = skill.path.as_deref().map(PathBuf::from);
        let editable_path = skill.editable.then(|| skill.path.clone()).flatten();
        let delete_busy = editable_path.as_ref().is_some_and(|path| {
            self.provider_page.pending_deletes.contains(
                &provider_editors::PendingDeleteTarget::Skill {
                    provider,
                    path: path.clone(),
                },
            )
        });
        let confirming_delete = !delete_busy
            && editable_path.as_ref().is_some_and(|path| {
                self.provider_page.pending_delete.as_ref()
                    == Some(&provider_editors::PendingDeleteTarget::Skill {
                        provider,
                        path: path.clone(),
                    })
            });
        let skill_name_for_delete = skill.name.clone();

        let inner = div()
            .py(px(10.0))
            .flex()
            .items_start()
            .gap(px(12.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_size(tokens::font::subhead())
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .child(SharedString::from(skill.name.clone())),
                            )
                            .child(mono_badge(&skill.slash_invocation, theme))
                            .when_some(skill.native_invocation.as_deref(), |row, native| {
                                row.child(subtle_pill(format!("→ {native}"), theme))
                            })
                            .child(subtle_pill(skill_source_label(&skill.source), theme))
                            .when(!skill.enabled, |row| {
                                row.child(status_pill(
                                    tr!("provider_page.status_disabled"),
                                    theme.warning,
                                    theme,
                                ))
                            }),
                    )
                    .when(!skill.description.is_empty(), |col| {
                        col.child(
                            div()
                                .mt(px(4.0))
                                .text_size(tokens::font::caption())
                                .line_height(sp(16.0))
                                .text_color(theme.text_secondary)
                                .whitespace_normal()
                                .child(SharedString::from(skill.description.clone())),
                        )
                    })
                    .when_some(skill.path.clone(), |col, path| {
                        col.child(
                            div()
                                .mt(px(4.0))
                                .font_family(crate::md::render::MONO_FAMILY)
                                .text_size(tokens::font::caption())
                                .text_color(theme.text_tertiary)
                                .truncate()
                                .child(SharedString::from(path)),
                        )
                    }),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        button(
                            SharedString::from(format!(
                                "use-skill-{}-{}-{}",
                                provider.id(),
                                idx,
                                skill.name
                            )),
                            ButtonVariant::Secondary,
                            ButtonSize::Sm,
                            false,
                            theme,
                        )
                        .accessibility_label(tr!("provider_page.use_command"))
                        .tooltip(tr!("provider_page.insert_in_composer"))
                        .child(icon(
                            "icons/corner-down-right.svg",
                            tokens::size::ICON_XS,
                            theme.text_secondary,
                        ))
                        .child(tr!("provider_page.use_command"))
                        .on_activation(cx, move |this, window, cx| {
                            this.insert_slash_in_composer(
                                provider,
                                insert_text.clone(),
                                window,
                                cx,
                            );
                        }),
                    )
                    .child(
                        outlined_icon_button(
                            SharedString::from(format!(
                                "copy-skill-{}-{}-{}",
                                provider.id(),
                                idx,
                                skill.name
                            )),
                            ButtonSize::Sm,
                            false,
                            theme,
                        )
                        .tooltip(if copied {
                            tr!("common.copied")
                        } else {
                            tr!("common.copy")
                        })
                        .child(icon(
                            if copied {
                                "icons/check.svg"
                            } else {
                                "icons/copy.svg"
                            },
                            tokens::size::ICON_XS,
                            theme.text_secondary,
                        ))
                        .on_activation(cx, move |this, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                            this.show_control_copied(&copy_key, cx);
                        }),
                    )
                    .when_some(reveal_path, |row, path| {
                        row.child(
                            outlined_icon_button(
                                SharedString::from(format!(
                                    "reveal-skill-{}-{}-{}",
                                    provider.id(),
                                    idx,
                                    skill.name
                                )),
                                ButtonSize::Sm,
                                false,
                                theme,
                            )
                            .tooltip(tr!("provider_page.reveal_in_finder"))
                            .child(icon(
                                "icons/folder-open.svg",
                                tokens::size::ICON_XS,
                                theme.text_secondary,
                            ))
                            .on_activation(cx, move |this, _, cx| {
                                this.show_provider_location(&path, false, cx);
                            }),
                        )
                    })
                    .when_some(editable_path, |row, path| {
                        let edit_path = path.clone();
                        let del_path = path.clone();
                        let del_name = skill_name_for_delete.clone();
                        let row = row.child(
                            outlined_icon_button(
                                SharedString::from(format!(
                                    "edit-skill-{}-{}-{}",
                                    provider.id(),
                                    idx,
                                    skill.name
                                )),
                                ButtonSize::Sm,
                                delete_busy,
                                theme,
                            )
                            .tooltip(tr!("common.edit"))
                            .child(icon(
                                "icons/pencil.svg",
                                tokens::size::ICON_XS,
                                theme.text_secondary,
                            ))
                            .when(!delete_busy, |el| {
                                el.on_activation(cx, move |this, window, cx| {
                                    this.open_edit_skill_modal(
                                        provider,
                                        edit_path.clone(),
                                        window,
                                        cx,
                                    );
                                })
                            }),
                        );
                        if confirming_delete {
                            row.child(
                                button(
                                    SharedString::from(format!(
                                        "confirm-del-skill-{}-{}-{}",
                                        provider.id(),
                                        idx,
                                        skill.name
                                    )),
                                    ButtonVariant::Destructive,
                                    ButtonSize::Sm,
                                    delete_busy,
                                    theme,
                                )
                                .label(tr!("provider_page.confirm_delete"))
                                .when(!delete_busy, |el| {
                                    el.on_activation(cx, move |this, _, cx| {
                                        this.delete_provider_skill(
                                            provider,
                                            del_path.clone(),
                                            del_name.clone(),
                                            cx,
                                        );
                                    })
                                }),
                            )
                            .child(
                                button(
                                    SharedString::from(format!(
                                        "cancel-del-skill-{}-{}-{}",
                                        provider.id(),
                                        idx,
                                        skill.name
                                    )),
                                    ButtonVariant::Ghost,
                                    ButtonSize::Sm,
                                    delete_busy,
                                    theme,
                                )
                                .label(tr!("common.cancel"))
                                .when(!delete_busy, |el| {
                                    el.on_activation(cx, |this, _, cx| {
                                        this.provider_page.pending_delete = None;
                                        cx.notify();
                                    })
                                }),
                            )
                        } else {
                            row.child(
                                outlined_icon_button(
                                    SharedString::from(format!(
                                        "del-skill-{}-{}-{}",
                                        provider.id(),
                                        idx,
                                        skill.name
                                    )),
                                    ButtonSize::Sm,
                                    delete_busy,
                                    theme,
                                )
                                .tooltip(tr!("common.delete"))
                                .child(icon(
                                    "icons/trash.svg",
                                    tokens::size::ICON_XS,
                                    theme.text_secondary,
                                ))
                                .when(!delete_busy, |el| {
                                    el.on_activation(cx, move |this, _, cx| {
                                        this.provider_page.pending_delete =
                                            Some(provider_editors::PendingDeleteTarget::Skill {
                                                provider,
                                                path: del_path.clone(),
                                            });
                                        cx.notify();
                                    })
                                }),
                            )
                        }
                    }),
            );
        virtual_card_row(idx, total, theme, inner).into_any_element()
    }

    fn render_provider_skills_detail(
        &self,
        provider: ProviderKind,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let pending = self.is_inspection_pending(provider);
        let snapshot = self.current_inspection_snapshot(provider);

        let refresh_btn = button(
            SharedString::from(format!("provider-skills-refresh-{}", provider.id())),
            ButtonVariant::Secondary,
            ButtonSize::Md,
            pending,
            theme,
        )
        .child(if pending {
            spinner(tokens::size::ICON_SM, theme.text_secondary).into_any_element()
        } else {
            icon(
                "icons/rotate-cw.svg",
                tokens::size::ICON_SM,
                theme.text_secondary,
            )
            .into_any_element()
        })
        .accessibility_label(tr!("common.refresh"))
        .child(tr!("common.refresh"))
        .when(!pending, |el| {
            el.on_activation(cx, move |this, _, cx| {
                this.invalidate_composer_sources(cx);
                this.ensure_provider_inspection(provider, true, cx);
            })
        });

        let toolbar = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(self.provider_page.filter_field("provider-skills-filter"))
            .child(div().flex_1())
            .child(refresh_btn);

        let Some(snapshot) = snapshot else {
            let body = if pending {
                inspection_skeleton(theme).into_any_element()
            } else {
                inspection_error_card(provider, self.current_inspection_error(provider), theme, cx)
                    .into_any_element()
            };
            return self.render_virtualized_empty_shell(toolbar, body);
        };

        let query: &str = &self.provider_page.filter_query;
        let items = self.sync_detail_list_cache(provider, ProviderSection::Skills, || {
            let mut rows = Vec::new();
            let matched: Vec<usize> = snapshot
                .skills
                .iter()
                .enumerate()
                .filter_map(|(skill_index, skill)| {
                    let matches = query.is_empty()
                        || skill.name.to_ascii_lowercase().contains(query)
                        || skill.description.to_ascii_lowercase().contains(query)
                        || skill.source.to_ascii_lowercase().contains(query);
                    matches.then_some(skill_index)
                })
                .collect();
            if matched.is_empty() {
                rows.push(DetailListItem::Empty {
                    title: if snapshot.skills.is_empty() {
                        tr!("provider_page.no_skills")
                    } else {
                        tr!("provider_page.no_filter_matches")
                    },
                    hint: if snapshot.skills.is_empty() {
                        tr!("provider_page.no_skills_hint")
                    } else {
                        tr!("provider_page.no_filter_matches_hint")
                    },
                });
            } else {
                let total = matched.len();
                for (filtered_index, skill_index) in matched.into_iter().enumerate() {
                    rows.push(DetailListItem::Skill {
                        filtered_index,
                        total,
                        skill_index,
                    });
                }
            }
            if !snapshot.skill_dirs.is_empty() {
                rows.push(DetailListItem::Dirs);
            }
            rows
        });
        self.render_virtualized_detail_shell(toolbar, items, provider, ProviderSection::Skills, cx)
    }

    // ── Section 7: MCP (platform-recognized MCP servers) ───────────────────

    fn render_mcp_row(
        &self,
        provider: ProviderKind,
        idx: usize,
        total: usize,
        server: &ProviderMcpServer,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let status_color = if !server.enabled {
            theme.text_tertiary
        } else if server.status.as_deref().is_some_and(|s| {
            s.to_ascii_lowercase().contains("error") || s.to_ascii_lowercase().contains("fail")
        }) {
            theme.danger
        } else {
            theme.success
        };
        let state_text = if let Some(status) = &server.status {
            status.clone()
        } else if server.enabled {
            tr!("provider_page.toggle_enabled")
        } else {
            tr!("provider_page.status_disabled")
        };
        let transport_color = match server.transport {
            McpTransportKind::Stdio => theme.text_secondary,
            McpTransportKind::Http | McpTransportKind::Sse => theme.accent,
            McpTransportKind::Unknown => theme.text_tertiary,
        };
        let server_scope = server.scope.clone().unwrap_or_else(|| "user".to_owned());
        let server_name = server.name.clone();
        let server_config_path = server.config_path.clone();
        let server_enabled = server.enabled;
        let server_editable = server.editable;
        let toggle_key = provider_editors::mcp_toggle_key(
            provider,
            &server_scope,
            &server_name,
            server_config_path.as_deref(),
        );
        let toggle_busy = self.provider_page.mcp_toggle_pending.contains(&toggle_key);
        let delete_target = provider_editors::PendingDeleteTarget::Mcp {
            provider,
            name: server_name.clone(),
            scope: server_scope.clone(),
            config_path: server_config_path.clone(),
        };
        let delete_busy = self.provider_page.pending_deletes.contains(&delete_target);
        let row_busy = toggle_busy || delete_busy;
        let confirming_delete = server_editable
            && !row_busy
            && self.provider_page.pending_delete.as_ref() == Some(&delete_target);

        let right_controls: AnyElement = if server_editable {
            let toggle_name = server_name.clone();
            let toggle_scope = server_scope.clone();
            let toggle_path = server_config_path.clone();
            let edit_name = server_name.clone();
            let edit_scope = server_scope.clone();
            let edit_path = server_config_path.clone();
            let del_name = server_name.clone();
            let del_scope = server_scope.clone();
            let del_path = server_config_path.clone();
            let row = div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(toggle_switch(
                    SharedString::from(format!(
                        "mcp-toggle-{}-{}-{}",
                        provider.id(),
                        idx,
                        server_name
                    )),
                    tr!("providers.enable", provider = server_name.as_str()),
                    server_enabled,
                    row_busy,
                    *theme,
                    cx,
                    move |this, _, cx| {
                        this.toggle_provider_mcp_enabled(
                            provider,
                            toggle_name.clone(),
                            toggle_scope.clone(),
                            toggle_path.clone(),
                            !server_enabled,
                            cx,
                        );
                    },
                ))
                .child(
                    outlined_icon_button(
                        SharedString::from(format!(
                            "edit-mcp-{}-{}-{}",
                            provider.id(),
                            idx,
                            server_name
                        )),
                        ButtonSize::Sm,
                        row_busy,
                        theme,
                    )
                    .tooltip(tr!("common.edit"))
                    .child(icon(
                        "icons/pencil.svg",
                        tokens::size::ICON_XS,
                        theme.text_secondary,
                    ))
                    .when(!row_busy, |el| {
                        el.on_activation(cx, move |this, window, cx| {
                            this.open_edit_mcp_modal(
                                provider,
                                edit_name.clone(),
                                edit_scope.clone(),
                                edit_path.clone(),
                                window,
                                cx,
                            );
                        })
                    }),
                );
            if confirming_delete {
                row.child(
                    button(
                        SharedString::from(format!(
                            "confirm-del-mcp-{}-{}-{}",
                            provider.id(),
                            idx,
                            server_name
                        )),
                        ButtonVariant::Destructive,
                        ButtonSize::Sm,
                        row_busy,
                        theme,
                    )
                    .label(tr!("provider_page.confirm_delete"))
                    .when(!row_busy, |el| {
                        el.on_activation(cx, move |this, _, cx| {
                            this.delete_provider_mcp(
                                provider,
                                del_name.clone(),
                                del_scope.clone(),
                                del_path.clone(),
                                cx,
                            );
                        })
                    }),
                )
                .child(
                    button(
                        SharedString::from(format!(
                            "cancel-del-mcp-{}-{}-{}",
                            provider.id(),
                            idx,
                            server_name
                        )),
                        ButtonVariant::Ghost,
                        ButtonSize::Sm,
                        row_busy,
                        theme,
                    )
                    .label(tr!("common.cancel"))
                    .when(!row_busy, |el| {
                        el.on_activation(cx, |this, _, cx| {
                            this.provider_page.pending_delete = None;
                            cx.notify();
                        })
                    }),
                )
                .into_any_element()
            } else {
                row.child(
                    outlined_icon_button(
                        SharedString::from(format!(
                            "del-mcp-{}-{}-{}",
                            provider.id(),
                            idx,
                            server_name
                        )),
                        ButtonSize::Sm,
                        row_busy,
                        theme,
                    )
                    .tooltip(tr!("common.delete"))
                    .child(icon(
                        "icons/trash.svg",
                        tokens::size::ICON_XS,
                        theme.text_secondary,
                    ))
                    .when(!row_busy, |el| {
                        el.on_activation(cx, move |this, _, cx| {
                            this.provider_page.pending_delete =
                                Some(provider_editors::PendingDeleteTarget::Mcp {
                                    provider,
                                    name: del_name.clone(),
                                    scope: del_scope.clone(),
                                    config_path: del_path.clone(),
                                });
                            cx.notify();
                        })
                    }),
                )
                .into_any_element()
            }
        } else {
            div()
                .flex_none()
                .child(subtle_pill(tr!("provider_page.read_only"), theme))
                .into_any_element()
        };

        let inner = div()
            .py(px(11.0))
            .flex()
            .items_start()
            .gap(px(12.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(7.0))
                            .child(
                                div()
                                    .w(px(7.0))
                                    .h(px(7.0))
                                    .rounded_full()
                                    .flex_none()
                                    .bg(status_color),
                            )
                            .child(
                                div()
                                    .text_size(tokens::font::subhead())
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(if server.enabled {
                                        theme.text
                                    } else {
                                        theme.text_secondary
                                    })
                                    .child(SharedString::from(server.name.clone())),
                            )
                            .child(status_pill(
                                server.transport.label().to_owned(),
                                transport_color,
                                theme,
                            ))
                            .child(status_pill(state_text, status_color, theme))
                            .when_some(server.scope.as_deref(), |row, scope| {
                                row.child(subtle_pill(skill_source_label(scope), theme))
                            }),
                    )
                    .when(!server.target.is_empty(), |col| {
                        col.child(
                            div()
                                .pl(px(14.0))
                                .font_family(crate::md::render::MONO_FAMILY)
                                .text_size(tokens::font::caption())
                                .text_color(theme.text_secondary)
                                .truncate()
                                .child(SharedString::from(server.target.clone())),
                        )
                    })
                    .child(
                        div()
                            .pl(px(14.0))
                            .text_size(tokens::font::caption())
                            .text_color(theme.text_tertiary)
                            .child(SharedString::from(tr!(
                                "provider_page.source_label",
                                source = server.source
                            ))),
                    ),
            )
            .child(right_controls);
        virtual_card_row(idx, total, theme, inner).into_any_element()
    }

    fn render_provider_mcp_detail(
        &self,
        provider: ProviderKind,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let pending = self.is_inspection_pending(provider);
        let snapshot = self.current_inspection_snapshot(provider);

        let refresh_btn = button(
            SharedString::from(format!("provider-mcp-refresh-{}", provider.id())),
            ButtonVariant::Secondary,
            ButtonSize::Md,
            pending,
            theme,
        )
        .child(if pending {
            spinner(tokens::size::ICON_SM, theme.text_secondary).into_any_element()
        } else {
            icon(
                "icons/rotate-cw.svg",
                tokens::size::ICON_SM,
                theme.text_secondary,
            )
            .into_any_element()
        })
        .accessibility_label(tr!("common.refresh"))
        .child(tr!("common.refresh"))
        .when(!pending, |el| {
            el.on_activation(cx, move |this, _, cx| {
                this.ensure_provider_inspection(provider, true, cx);
            })
        });

        let toolbar = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(self.provider_page.filter_field("provider-mcp-filter"))
            .child(div().flex_1())
            .child(refresh_btn);

        let Some(snapshot) = snapshot else {
            let body = if pending {
                inspection_skeleton(theme).into_any_element()
            } else {
                inspection_error_card(provider, self.current_inspection_error(provider), theme, cx)
                    .into_any_element()
            };
            return self.render_virtualized_empty_shell(toolbar, body);
        };

        let query: &str = &self.provider_page.filter_query;
        let items = self.sync_detail_list_cache(provider, ProviderSection::Mcp, || {
            let mut rows = Vec::new();
            if let Some(error) = &snapshot.mcp_error {
                rows.push(DetailListItem::Banner(error.clone()));
            }
            let matched: Vec<usize> = snapshot
                .mcp_servers
                .iter()
                .enumerate()
                .filter_map(|(server_index, server)| {
                    let matches = query.is_empty()
                        || server.name.to_ascii_lowercase().contains(query)
                        || server.target.to_ascii_lowercase().contains(query)
                        || server.source.to_ascii_lowercase().contains(query);
                    matches.then_some(server_index)
                })
                .collect();
            if matched.is_empty() {
                rows.push(DetailListItem::Empty {
                    title: if snapshot.mcp_servers.is_empty() {
                        tr!("provider_page.no_mcp_servers")
                    } else {
                        tr!("provider_page.no_filter_matches")
                    },
                    hint: if snapshot.mcp_servers.is_empty() {
                        tr!(
                            "provider_page.no_mcp_servers_hint",
                            provider = provider.display_name()
                        )
                    } else {
                        tr!("provider_page.no_filter_matches_hint")
                    },
                });
            } else {
                let total = matched.len();
                for (filtered_index, server_index) in matched.into_iter().enumerate() {
                    rows.push(DetailListItem::Mcp {
                        filtered_index,
                        total,
                        server_index,
                    });
                }
            }
            if !snapshot.mcp_config_paths.is_empty() {
                rows.push(DetailListItem::Dirs);
            }
            rows
        });
        self.render_virtualized_detail_shell(toolbar, items, provider, ProviderSection::Mcp, cx)
    }

    fn render_directories_card(
        &self,
        title: String,
        dirs: &[ProviderDirectoryInfo],
        id_prefix: &'static str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut rows = div().mt(px(8.0)).flex().flex_col();
        let total = dirs.len();
        for (idx, dir) in dirs.iter().enumerate() {
            let reveal_path = dir.exists.then(|| PathBuf::from(&dir.path));
            let copy_val = dir.path.clone();
            let copy_key = format!("{id_prefix}-{idx}-{}", dir.path);
            let copied = self.control_was_copied(&copy_key);

            rows = rows.child(
                div()
                    .py(px(7.0))
                    .when(idx + 1 != total, |el| {
                        el.border_b_1().border_color(theme.border)
                    })
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(subtle_pill(skill_source_label(&dir.scope), theme))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(crate::md::render::MONO_FAMILY)
                            .text_size(tokens::font::caption())
                            .text_color(if dir.exists {
                                theme.text
                            } else {
                                theme.text_tertiary
                            })
                            .child(SharedString::from(dir.path.clone())),
                    )
                    .child(
                        outlined_icon_button(
                            SharedString::from(format!("copy-{id_prefix}-{idx}")),
                            ButtonSize::Sm,
                            false,
                            theme,
                        )
                        .tooltip(if copied {
                            tr!("common.copied")
                        } else {
                            tr!("common.copy")
                        })
                        .child(icon(
                            if copied {
                                "icons/check.svg"
                            } else {
                                "icons/copy.svg"
                            },
                            tokens::size::ICON_XS,
                            theme.text_secondary,
                        ))
                        .on_activation(cx, move |this, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_val.clone()));
                            this.show_control_copied(&copy_key, cx);
                        }),
                    )
                    .when_some(reveal_path, |row, path| {
                        row.child(
                            outlined_icon_button(
                                SharedString::from(format!("reveal-{id_prefix}-{idx}")),
                                ButtonSize::Sm,
                                false,
                                theme,
                            )
                            .tooltip(tr!("provider_page.reveal_in_finder"))
                            .child(icon(
                                "icons/folder-open.svg",
                                tokens::size::ICON_XS,
                                theme.text_secondary,
                            ))
                            .on_activation(cx, move |this, _, cx| {
                                this.show_provider_location(&path, true, cx);
                            }),
                        )
                    }),
            );
        }
        section_card(theme)
            .child(
                div()
                    .text_size(tokens::font::subhead())
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.text)
                    .child(SharedString::from(title)),
            )
            .child(rows)
    }
}

/// Cache only source indices and group boundaries. Large catalogs are filtered
/// once per query and only visible rows construct labels, icons and controls.
fn model_list_items(
    provider: ProviderKind,
    models: &[ProviderModel],
    query: &str,
    has_presets: bool,
) -> Vec<DetailListItem> {
    let mut groups: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    let mut grouped = false;
    let mut count = 0;
    for (index, model) in models.iter().enumerate() {
        if !query.is_empty()
            && !model.name.to_ascii_lowercase().contains(query)
            && !model.id.to_ascii_lowercase().contains(query)
            && !model
                .sub_provider
                .as_deref()
                .is_some_and(|name| name.to_ascii_lowercase().contains(query))
        {
            continue;
        }
        grouped |= model.sub_provider.is_some();
        let key = model
            .sub_provider
            .as_deref()
            .unwrap_or_else(|| provider.short_name());
        groups.entry(key).or_default().push(index);
        count += 1;
    }
    let mut rows = Vec::with_capacity(count.max(1) + usize::from(has_presets));
    if has_presets {
        rows.push(DetailListItem::Presets);
    }
    if groups.is_empty() {
        let (title, hint) = if models.is_empty() {
            (
                tr!("provider_page.no_models"),
                tr!("provider_page.no_models_hint"),
            )
        } else {
            (
                tr!("provider_page.no_filter_matches"),
                tr!("provider_page.no_filter_matches_hint"),
            )
        };
        rows.push(DetailListItem::Empty { title, hint });
    }
    for (title, indices) in groups {
        let group_size = indices.len();
        for (group_index, model_index) in indices.into_iter().enumerate() {
            rows.push(DetailListItem::Model {
                model_index,
                group_index,
                group_size,
                group_title: (grouped && group_index == 0)
                    .then(|| SharedString::from(title.to_owned())),
            });
        }
    }
    rows
}

// ── Shared visual primitives ───────────────────────────────────────────────

fn section_card(theme: &Theme) -> Div {
    div()
        .w_full()
        .px(px(18.0))
        .py(px(14.0))
        .rounded(tokens::radius::lg())
        .border_1()
        .border_color(theme.border)
        .bg(theme.raised)
}

fn virtual_card_row(idx: usize, total: usize, theme: &Theme, inner: Div) -> Div {
    let is_first = idx == 0;
    let is_last = idx + 1 == total;
    div()
        .w_full()
        .max_w(px(PROVIDER_DETAIL_MAX_WIDTH))
        .mx_auto()
        .px(px(18.0))
        .bg(theme.raised)
        .border_l_1()
        .border_r_1()
        .border_color(theme.border)
        .when(is_first, |el| {
            el.pt(px(4.0)).border_t_1().rounded_t(tokens::radius::lg())
        })
        .when(is_last, |el| {
            el.pb(px(4.0)).border_b_1().rounded_b(tokens::radius::lg())
        })
        .child(inner.when(!is_last, |el| el.border_b_1().border_color(theme.border)))
}

fn status_pill(label: String, color: Hsla, theme: &Theme) -> gpui_component::tag::Tag {
    tag(theme.overlay, color, gpui::transparent_black())
        .rounded(px(9999.0))
        .child(SharedString::from(label))
}

fn subtle_pill(label: String, theme: &Theme) -> gpui_component::tag::Tag {
    tag(
        theme.overlay,
        theme.text_tertiary,
        gpui::transparent_black(),
    )
    .rounded(tokens::radius::xs())
    .child(SharedString::from(label))
}

fn mono_badge(text: &str, theme: &Theme) -> gpui_component::tag::Tag {
    tag(theme.inset, theme.text_secondary, gpui::transparent_black())
        .rounded(tokens::radius::xs())
        .font_family(crate::md::render::MONO_FAMILY)
        .child(SharedString::from(text.to_owned()))
}

fn info_banner(message: String, theme: &Theme) -> gpui_component::alert::Alert {
    use gpui_component::Sizable as _;
    gpui_component::alert::Alert::new("provider-info-banner", SharedString::from(message))
        .small()
        .bg(theme.inset)
        .border_color(theme.border)
        .text_color(theme.text_secondary)
}

fn empty_state_card(title: String, hint: String, theme: &Theme) -> Div {
    use gpui_component::empty::{Empty, EmptyDescription, EmptyHeader, EmptyTitle};
    section_card(theme).p_0().child(
        Empty::new().py(px(28.0)).header(
            EmptyHeader::new()
                .title(EmptyTitle::new().child(SharedString::from(title)))
                .description(EmptyDescription::new().child(SharedString::from(hint))),
        ),
    )
}

fn kpi_card(label: String, value: String, detail: String, theme: &Theme) -> Div {
    div()
        .flex_1()
        .min_w(px(170.0))
        .px(px(16.0))
        .py(px(12.0))
        .rounded(tokens::radius::lg())
        .border_1()
        .border_color(theme.border)
        .bg(theme.raised)
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(
            div()
                .text_size(tokens::font::caption())
                .text_color(theme.text_tertiary)
                .child(SharedString::from(label)),
        )
        .child(
            div()
                .text_size(tokens::font::page_title())
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text)
                .child(SharedString::from(value)),
        )
        .child(
            div()
                .text_size(tokens::font::caption())
                .text_color(theme.text_tertiary)
                .truncate()
                .child(SharedString::from(detail)),
        )
}

fn inspection_skeleton(theme: &Theme) -> AnyElement {
    skeleton::pulse(
        div()
            .flex()
            .flex_col()
            .gap(tokens::space::md())
            .child(skeleton::block(76.0, tokens::radius::lg(), theme))
            .child(skeleton::block(120.0, tokens::radius::lg(), theme)),
    )
}

fn inspection_error_card(
    provider: ProviderKind,
    detail: Option<String>,
    theme: &Theme,
    cx: &mut Context<Launcher>,
) -> AnyElement {
    use gpui_component::Sizable as _;
    let message = detail.unwrap_or_else(|| tr!("provider_page.inspection_failed"));
    div()
        .flex()
        .items_center()
        .gap(px(12.0))
        .child(
            div().flex_1().min_w_0().child(
                gpui_component::alert::Alert::error(
                    SharedString::from(format!("provider-inspect-error-{}", provider.id())),
                    SharedString::from(message),
                )
                .title(tr!("provider_page.inspection_failed"))
                .small(),
            ),
        )
        .child(
            button(
                SharedString::from(format!("provider-inspect-retry-{}", provider.id())),
                ButtonVariant::Secondary,
                ButtonSize::Sm,
                false,
                theme,
            )
            .label(tr!("provider_page.retry"))
            .on_activation(cx, move |this, _, cx| {
                this.ensure_provider_inspection(provider, true, cx);
            }),
        )
        .into_any_element()
}

fn skill_source_label(source: &str) -> String {
    match source {
        "builtin" => tr!("command_scope.builtin"),
        "user" => tr!("command_scope.user"),
        "project" => tr!("command_scope.project"),
        "launcher" => tr!("command_scope.launcher"),
        "plugin" => tr!("provider_page.source_plugin"),
        "crossTool" => tr!("provider_page.source_cross_tool"),
        "cli" => tr!("provider_page.source_cli"),
        other => other.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(id: &str, name: &str, sub_provider: Option<&str>) -> ProviderModel {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": name, "sub_provider": sub_provider,
        }))
        .unwrap()
    }

    #[test]
    fn catalog_rows_preserve_groups_source_order_and_filtered_boundaries() {
        let models = [
            model("id-1", "Turbo", Some("Beta")),
            model("id-2", "Fast", Some("Alpha")),
            model("id-3", "Small", Some("Beta")),
            model("id-4", "Local", None),
        ];
        let rows = model_list_items(ProviderKind::Codex, &models, "", true);
        assert!(matches!(rows.first(), Some(DetailListItem::Presets)));
        let layout: Vec<_> = rows[1..]
            .iter()
            .map(|row| {
                let DetailListItem::Model {
                    model_index,
                    group_index,
                    group_size,
                    group_title,
                } = row
                else {
                    panic!("expected model row")
                };
                (
                    *model_index,
                    *group_index,
                    *group_size,
                    group_title.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            layout,
            [
                (1, 0, 1, Some("Alpha")),
                (0, 0, 2, Some("Beta")),
                (2, 1, 2, None),
                (3, 0, 1, Some(ProviderKind::Codex.short_name())),
            ]
        );
        let rows = model_list_items(ProviderKind::Codex, &models, "beta", false);
        assert_eq!(rows.len(), 2);
        for query in ["id-3", "small"] {
            let rows = model_list_items(ProviderKind::Codex, &models, query, false);
            assert!(matches!(rows.as_slice(), [DetailListItem::Model {
                model_index: 2, group_index: 0, group_size: 1, group_title: Some(title)
            }] if title.as_ref() == "Beta"));
        }
        let rows = model_list_items(ProviderKind::Codex, &models, "local", false);
        assert!(matches!(
            rows.as_slice(),
            [DetailListItem::Model {
                model_index: 3,
                group_title: None,
                ..
            }]
        ));
        let rows = model_list_items(ProviderKind::Codex, &models, "missing", true);
        assert!(matches!(
            rows.as_slice(),
            [DetailListItem::Presets, DetailListItem::Empty { .. }]
        ));
    }

    #[gpui::test]
    fn model_list_builds_only_viewport_and_overscan_rows(cx: &mut gpui::TestAppContext) {
        struct Catalog {
            page: ProviderPageState,
            width: Pixels,
            measured: Rc<RefCell<Vec<usize>>>,
        }
        impl gpui::Render for Catalog {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let rows = self.page.cached_detail_items(
                    DetailListKey::Models {
                        provider: ProviderKind::Codex,
                        query: SharedString::default(),
                    },
                    || {
                        (0..10_000)
                            .map(|index| DetailListItem::Model {
                                model_index: index,
                                group_index: index,
                                group_size: 10_000,
                                group_title: None,
                            })
                            .collect()
                    },
                );
                let measured = self.measured.clone();
                div()
                    .w(self.width)
                    .h(px(360.))
                    .flex()
                    .flex_col()
                    .child(self.page.detail_list(
                        ProviderSection::Models,
                        rows,
                        move |item, _, _| {
                            let DetailListItem::Model { model_index, .. } = item else {
                                unreachable!()
                            };
                            measured.borrow_mut().push(model_index);
                            div().h(px(MODEL_ROW_HEIGHT_HINT)).into_any_element()
                        },
                    ))
            }
        }
        cx.update(gpui_component::init);
        let measured = Rc::new(RefCell::new(Vec::new()));
        let (view, cx) = cx.add_window_view(|window, cx| {
            let input = cx.new(|cx| InputState::new(window, cx));
            Catalog {
                page: ProviderPageState::new(input, window, cx),
                width: px(480.),
                measured: measured.clone(),
            }
        });
        for (first, width) in [(0, 480.), (9_900, 480.), (9_900, 360.)] {
            measured.borrow_mut().clear();
            view.update(cx, |catalog, cx| {
                catalog.width = px(width);
                catalog.page.detail_list_state.scroll_to(ListOffset {
                    item_ix: first,
                    offset_in_item: px(0.),
                });
                cx.notify();
            });
            cx.run_until_parked();
            // The first layout and a width change both invalidate GPUI's
            // estimates. The thumb must still represent all 10,000 rows.
            view.read_with(cx, |catalog, _| {
                assert_eq!(
                    catalog.page.detail_list_state.max_offset_for_scrollbar().y,
                    px(10_000. * MODEL_ROW_HEIGHT_HINT - 360.),
                );
            });
            let rows = measured.borrow();
            assert!(rows.contains(&first), "missing visible row {first}");
            // Six rows fit, plus four rows of overscan per side. Allow
            // extra measurement passes, but never a walk through the catalog.
            assert!(rows.len() <= 64, "{} builds at {first}", rows.len());
        }
    }

    #[gpui::test]
    fn catalog_cache_reuses_rows_until_search_or_discovery_changes(cx: &mut gpui::TestAppContext) {
        struct Catalog(ProviderPageState);
        impl gpui::Render for Catalog {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().child(self.0.filter_field("catalog-filter"))
            }
        }

        cx.update(gpui_component::init);
        let (view, cx) = cx.add_window_view(|window, cx| {
            let input = cx.new(|cx| InputState::new(window, cx).default_value("  TuRbO "));
            Catalog(ProviderPageState::new(input, window, cx))
        });
        view.update(cx, |catalog, cx| {
            let state = &mut catalog.0;
            state.update_filter(cx);
            assert_eq!(state.filter_query.as_ref(), "turbo");
            let key = DetailListKey::Models {
                provider: ProviderKind::Codex,
                query: state.filter_query.clone(),
            };
            let original =
                state.cached_detail_items(key.clone(), || vec![DetailListItem::Presets; 2_000]);
            let top = ListOffset {
                item_ix: 127,
                offset_in_item: px(7.0),
            };
            state.detail_list_state.scroll_to(top);
            state.invalidate_models(ProviderKind::Claude);
            let cached =
                state.cached_detail_items(key.clone(), || panic!("rebuilt unchanged catalog"));
            assert!(Rc::ptr_eq(&original, &cached));

            state.invalidate_models(ProviderKind::Codex);
            let refreshed = state.cached_detail_items(key, || vec![DetailListItem::Presets; 2_000]);
            assert!(!Rc::ptr_eq(&original, &refreshed));
            assert_eq!(state.detail_list_state.logical_scroll_top(), top);
            state.reset_filter(cx);
            let cleared = state.cached_detail_items(
                DetailListKey::Models {
                    provider: ProviderKind::Codex,
                    query: state.filter_query.clone(),
                },
                Vec::new,
            );
            assert!(cleared.is_empty());
            assert_eq!(
                state.detail_list_state.logical_scroll_top(),
                ListOffset::default()
            );
        });
        view.read_with(cx, |catalog, cx| {
            assert!(catalog.0.filter_input.read(cx).value().is_empty());
        });
    }

    #[test]
    fn provider_sections_tailor_to_capabilities() {
        let claude = sections_for_provider(ProviderKind::Claude);
        assert!(claude.contains(&ProviderSection::Usage));
        assert!(claude.contains(&ProviderSection::Mcp));
        assert!(claude.contains(&ProviderSection::Quota));
        assert!(claude.contains(&ProviderSection::Skills));
        assert!(claude.contains(&ProviderSection::Commands));

        let cursor = sections_for_provider(ProviderKind::Cursor);
        assert!(!cursor.contains(&ProviderSection::Usage));
        assert!(cursor.contains(&ProviderSection::Mcp));

        let deepseek = sections_for_provider(ProviderKind::DeepSeek);
        assert!(!deepseek.contains(&ProviderSection::Usage));
        assert!(!deepseek.contains(&ProviderSection::Mcp));
        assert!(deepseek.contains(&ProviderSection::Quota));
        assert!(deepseek.contains(&ProviderSection::Skills));
    }
}
