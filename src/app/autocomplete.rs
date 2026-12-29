//! The composer's autocompletion popup: slash commands and `@` file mentions.
//!
//! The popup is a pure view over prefetched data. Command and file indexes are
//! discovered on the background executor into `QueryCache`s and mirrored into
//! plain fields the frame reads; the filter over them is memoized per
//! keystroke, so a caret blink re-renders the popup without re-fuzzy-matching
//! the workspace.
//!
//! Keys follow the model picker's split: the composer keeps real focus the
//! whole time and the popup's selection is only drawn. While the popup is
//! open the composer card declares the `ComposerAutocomplete` key context, and
//! `up`/`down`/`enter`/`tab`/`escape` reach it as actions that outrank the
//! field's own bindings; when it closes the context disappears and `enter`
//! submits again.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gpui::{Anchor, App, Bounds, HighlightStyle, Pixels, StyledText, anchored, deferred};
use nucleo_matcher::Matcher;

use crate::app::host_picker::HostPickerMode;
use crate::composer_complete::{
    self, CommandScope, FILE_INDEX_CAP, FILTER_CAP, FileEntry, Scored, SlashCommand, Trigger,
    TriggerKind, highlight_byte_ranges, is_mention_boundary_before,
};
use crate::platform::key_binding;
use crate::ui::menu::{ConfirmEntry, DismissMenu, SelectNextEntry, SelectPreviousEntry};

use super::composer::{GitCommands, next_picker_highlight};
use super::*;

/// Key context the composer card declares while the popup is open.
const AUTOCOMPLETE_CONTEXT: &str = "ComposerAutocomplete > TextInput";
const AUTOCOMPLETE_LOADING_CONTEXT: &str = "ComposerAutocompleteLoading > TextInput";
const MENTION_DIR_CACHE_CAP: usize = 32;
const MENTION_DIR_PAGE_LIMIT: usize = 500;

/// Prefetch for a mention anywhere in the draft. Moving the caret into an
/// earlier token need not produce another edit, and email addresses are common.
fn has_file_mention(text: &str) -> bool {
    text.match_indices('@').any(|(index, _)| {
        index == 0
            || text[..index]
                .chars()
                .next_back()
                .is_some_and(is_mention_boundary_before)
    })
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum FileMentionMode {
    Relative,
    Absolute {
        dir: PathBuf,
        filter: String,
        show_hidden: bool,
    },
}

fn parse_file_mention_query(query: &str) -> FileMentionMode {
    if query.starts_with('/') {
        let last_slash = query.rfind('/').unwrap_or(0);
        let dir_str = if last_slash == 0 {
            "/"
        } else {
            &query[..last_slash]
        };
        let filter = &query[last_slash + 1..];
        return FileMentionMode::Absolute {
            dir: PathBuf::from(dir_str),
            filter: filter.to_owned(),
            show_hidden: filter.starts_with('.'),
        };
    }
    if query == "~" || query.starts_with("~/") {
        let (dir_str, filter) = if query == "~" || query == "~/" {
            ("~", "")
        } else {
            let last_slash = query.rfind('/').unwrap_or(1);
            (&query[..last_slash], &query[last_slash + 1..])
        };
        return FileMentionMode::Absolute {
            dir: PathBuf::from(dir_str),
            filter: filter.to_owned(),
            show_hidden: filter.starts_with('.'),
        };
    }
    FileMentionMode::Relative
}

#[derive(Clone)]
pub(super) struct MentionDirListing {
    pub(super) resolved_dir: PathBuf,
    pub(super) entries: Vec<FileEntry>,
    pub(super) truncated: bool,
}

#[derive(Clone)]
pub(super) enum MentionDirState {
    Loading,
    Ready(MentionDirListing),
    Failed(String),
}

fn filter_directory_entries(
    entries: &[FileEntry],
    filter: &str,
    matcher: &mut Matcher,
) -> Vec<Scored<FileEntry>> {
    if filter.trim().is_empty() {
        return entries
            .iter()
            .take(FILTER_CAP)
            .cloned()
            .map(|item| Scored {
                item,
                positions: Vec::new(),
            })
            .collect();
    }
    let basenames: Vec<FileEntry> = entries
        .iter()
        .map(|entry| {
            let trimmed = entry.path.trim_end_matches('/');
            let name_start = trimmed.rfind('/').map_or(0, |index| index + 1);
            FileEntry {
                path: entry.path[name_start..].to_owned(),
                is_dir: entry.is_dir,
            }
        })
        .collect();
    let matched = composer_complete::filter_files(&basenames, filter, matcher);
    matched
        .into_iter()
        .filter_map(|scored| {
            let full = entries
                .iter()
                .find(|entry| {
                    let trimmed = entry.path.trim_end_matches('/');
                    let name_start = trimmed.rfind('/').map_or(0, |index| index + 1);
                    entry.path[name_start..] == scored.item.path && entry.is_dir == scored.item.is_dir
                })?
                .clone();
            let trimmed = full.path.trim_end_matches('/');
            let name_start = trimmed.rfind('/').map_or(0, |index| index + 1);
            let char_offset = full.path[..name_start].chars().count() as u32;
            let positions = scored
                .positions
                .into_iter()
                .map(|pos| pos + char_offset)
                .collect();
            Some(Scored {
                item: full,
                positions,
            })
        })
        .collect()
}

/// Bind the popup's keys. Must run after [`crate::input::init`]: `enter` and
/// the arrows tie with the field's own bindings at the `ComposerInput` depth,
/// and the tie goes to whichever was registered last.
pub fn init(cx: &mut App) {
    cx.bind_keys([
        key_binding("down", SelectNextEntry, Some(AUTOCOMPLETE_CONTEXT), cx),
        key_binding("up", SelectPreviousEntry, Some(AUTOCOMPLETE_CONTEXT), cx),
        // The field binds the emacs spelling of the arrows too; while the
        // popup owns them they must move the highlight, not the caret.
        key_binding("ctrl-n", SelectNextEntry, Some(AUTOCOMPLETE_CONTEXT), cx),
        key_binding(
            "ctrl-p",
            SelectPreviousEntry,
            Some(AUTOCOMPLETE_CONTEXT),
            cx,
        ),
        key_binding("enter", ConfirmEntry, Some(AUTOCOMPLETE_CONTEXT), cx),
        key_binding("tab", ConfirmEntry, Some(AUTOCOMPLETE_CONTEXT), cx),
        key_binding("escape", DismissMenu, Some(AUTOCOMPLETE_CONTEXT), cx),
        key_binding(
            "escape",
            DismissMenu,
            Some(AUTOCOMPLETE_LOADING_CONTEXT),
            cx,
        ),
    ]);
}

pub(super) enum AutocompleteRow {
    Command(Scored<SlashCommand>),
    File {
        scored: Scored<FileEntry>,
        drill_into_dir: bool,
    },
    BrowseFiles {
        absolute: bool,
        initial_dir: Option<PathBuf>,
    },
}

/// Filter results for one (kind, query, source generation) — the popup's rows
/// are recomputed on a keystroke, not on every frame the caret blinks.
struct ResultsMemo {
    kind: TriggerKind,
    query: String,
    /// Monotonic generation of the source index the rows were filtered from,
    /// avoiding `Rc::as_ptr` allocator-reuse ABA.
    generation: u64,
    // Repository discovery can finish independently of the command index.
    git: GitCommands,
    rows: Rc<Vec<AutocompleteRow>>,
}

/// Cross-frame state for the popup. All interior-mutable: the render path
/// reconciles it from `&self`, the same way the transcript anchors do.
pub(super) struct AutocompleteUi {
    /// The trigger as of the last frame, for detecting query/site changes.
    token: RefCell<Option<Trigger>>,
    /// Keyboard cursor over the filtered rows: the popup opens with the first
    /// row selected, and every token change snaps back to it so the best
    /// match is always the one `enter` takes. Clamped to the list at use.
    highlight: Cell<usize>,
    /// Escape pressed on the current token; cleared the moment it changes.
    dismissed: Cell<bool>,
    scroll: ScrollHandle,
    /// The composer card's bounds as of the last frame, recorded by a probe,
    /// so the popup can anchor above the card at the card's own width.
    card_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    results: RefCell<Option<ResultsMemo>>,
    matcher: RefCell<Matcher>,
}

impl AutocompleteUi {
    pub(super) fn new() -> Self {
        Self {
            token: RefCell::new(None),
            highlight: Cell::new(0),
            dismissed: Cell::new(false),
            scroll: ScrollHandle::new(),
            card_bounds: Rc::new(Cell::new(None)),
            results: RefCell::new(None),
            matcher: RefCell::new(composer_complete::matcher()),
        }
    }

    /// The cell the composer card's bounds probe writes into.
    pub(super) fn card_bounds_cell(&self) -> Rc<Cell<Option<Bounds<Pixels>>>> {
        self.card_bounds.clone()
    }
}

impl Launcher {
    /// Refresh the drawn command and file indexes for the selected session.
    ///
    /// A cache hit lands immediately; a miss starts discovery on the
    /// background executor and re-runs this when it arrives. Nothing here may
    /// touch the filesystem directly.
    pub(super) fn refresh_composer_sources(&mut self, cx: &mut Context<Self>) {
        let Some(project_path) = self
            .selected_workspace_path()
            .map(std::path::Path::to_path_buf)
        else {
            self.slash_command_index = Rc::new(Vec::new());
            self.slash_command_index_generation =
                self.slash_command_index_generation.wrapping_add(1);
            self.slash_command_index_key = None;
            self.slash_command_index_loading = false;
            self.clear_mention_file_index();
            self.composer_autocomplete.results.borrow_mut().take();
            return;
        };
        let provider = self.active_composer_provider();
        let reported = self.reported_commands_for_provider(provider);
        let binary_override = self
            .server
            .state
            .provider_binary_overrides
            .get(&provider)
            .cloned();

        let command_key = (provider, project_path.clone(), binary_override.clone());
        match self
            .slash_command_requests
            .read(&mut self.slash_commands, &command_key)
        {
            Query::Ready(commands) => {
                self.slash_command_index = Rc::new(composer_complete::merge_reported_commands(
                    &commands, &reported,
                ));
                self.slash_command_index_generation =
                    self.slash_command_index_generation.wrapping_add(1);
                self.slash_command_index_key = Some(command_key);
                self.slash_command_index_loading = false;
                self.composer_autocomplete.results.borrow_mut().take();
            }
            Query::Pending => {
                self.slash_command_index_loading = true;
                // A scan for this key is in flight or deferred. Anything drawn
                // meanwhile must not be another provider's list.
                if self.slash_command_index_key.as_ref() != Some(&command_key) {
                    self.slash_command_index = Rc::new(Vec::new());
                    self.slash_command_index_generation =
                        self.slash_command_index_generation.wrapping_add(1);
                    self.slash_command_index_key = None;
                    self.composer_autocomplete.results.borrow_mut().take();
                }
            }
            Query::Missing(token) => {
                self.slash_command_index_loading = true;
                if self.slash_command_index_key.as_ref() != Some(&command_key) {
                    self.slash_command_index = Rc::new(Vec::new());
                    self.slash_command_index_generation =
                        self.slash_command_index_generation.wrapping_add(1);
                    self.slash_command_index_key = None;
                    self.composer_autocomplete.results.borrow_mut().take();
                }
                let path = project_path.clone();
                let origin = self.server.applied_connection();
                cx.spawn(async move |launcher, cx| {
                    let client = origin.client.clone();
                    let result = cx
                        .background_executor()
                        .spawn(async move {
                            let workspace = launcher_client::WorkspaceClient::new(client);
                            match workspace.request(
                                launcher_client::WorkspaceOperation::DiscoverSlashCommands {
                                    provider,
                                    project_root: path,
                                    binary_override,
                                },
                            ) {
                                Ok(launcher_client::WorkspaceResult::SlashCommands {
                                    commands,
                                }) => Ok(commands),
                                Ok(_) => {
                                    Err("unexpected daemon response for slash commands".to_owned())
                                }
                                Err(error) => Err(error.to_string()),
                            }
                        })
                        .await;
                    launcher
                        .update(cx, |launcher, cx| {
                            if !launcher.server.accepts(&origin) {
                                launcher.slash_commands.abandon(token);
                                return;
                            }
                            let deferred = launcher.slash_command_requests.finish(&token);
                            match result {
                                Ok(commands) => {
                                    if launcher.slash_commands.fulfill(token, commands)
                                        || deferred.is_some()
                                    {
                                        launcher.refresh_composer_sources(cx);
                                        cx.notify();
                                    }
                                }
                                Err(error) => {
                                    let mut event = launcher_diagnostics::Event::new(
                                        "autocomplete.discover_commands_failed",
                                    );
                                    event.provider = Some(provider.id());
                                    event.describe(&error);
                                    event.warn();
                                    launcher.slash_commands.abandon(token);
                                    if deferred.is_some() {
                                        launcher.refresh_composer_sources(cx);
                                    } else if launcher.selected_workspace_path()
                                        == Some(command_key.1.as_path())
                                        && launcher.active_composer_provider() == provider
                                        && launcher
                                            .server
                                            .state
                                            .provider_binary_overrides
                                            .get(&provider)
                                            == command_key.2.as_ref()
                                    {
                                        launcher.slash_command_index_loading = false;
                                    }
                                    cx.notify();
                                }
                            }
                        })
                        .ok();
                })
                .detach();
            }
        }

        // Slash commands also participate in submission. The file index is
        // only for suggestions, so an invalidation with no @ in the draft
        // needn't rescan or transfer up to 50,000 paths on every turn.
        if self.mention_files.peek(&project_path).is_none()
            && !self.mention_files.is_loading(&project_path)
            && !has_file_mention(self.composer.read(cx).content(cx))
        {
            self.clear_mention_file_index();
            self.sync_composer_semantic_tags(cx);
            return;
        }
        self.refresh_mention_files(project_path, cx);
        self.sync_composer_semantic_tags(cx);
    }

    fn clear_mention_file_index(&mut self) {
        if self.mention_file_index_path.take().is_some() {
            self.mention_file_index = Arc::new(Vec::new());
            self.mention_file_index_generation = self.mention_file_index_generation.wrapping_add(1);
        }
        self.mention_file_index_loading = false;
    }

    pub(super) fn prepare_file_mentions(&mut self, cx: &mut Context<Self>) {
        let (content, cursor) = {
            let input = self.composer.read(cx);
            (input.content(cx).to_owned(), input.cursor(cx))
        };
        if let Some(trigger) = composer_complete::detect_trigger(&content, cursor)
            && trigger.kind == TriggerKind::File
            && let FileMentionMode::Absolute {
                dir, show_hidden, ..
            } = parse_file_mention_query(&trigger.query)
        {
            self.prepare_mention_dir(dir, show_hidden, cx);
        }
        if self.mention_file_index_path.is_none()
            && !self.mention_file_index_loading
            && has_file_mention(&content)
            && let Some(path) = self.selected_workspace_path().map(Path::to_owned)
        {
            self.refresh_mention_files(path, cx);
        }
    }

    fn prepare_mention_dir(&mut self, dir: PathBuf, show_hidden: bool, cx: &mut Context<Self>) {
        let key = (dir.clone(), show_hidden);
        if self.mention_dirs.contains_key(&key) {
            return;
        }
        if self.mention_dirs.len() >= MENTION_DIR_CACHE_CAP
            && let Some(evict) = self
                .mention_dirs
                .keys()
                .find(|existing| **existing != key)
                .cloned()
        {
            self.mention_dirs.remove(&evict);
        }
        self.mention_dirs
            .insert(key.clone(), MentionDirState::Loading);
        self.mention_dirs_generation = self.mention_dirs_generation.wrapping_add(1);
        self.composer_autocomplete.results.borrow_mut().take();

        let origin = self.server.applied_connection();
        cx.spawn(async move |launcher, cx| {
            let client = origin.client.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    let workspace = launcher_client::WorkspaceClient::new(client);
                    match workspace.request(
                        launcher_client::WorkspaceOperation::BrowseDirectoryPage {
                            path: Some(dir),
                            query: String::new(),
                            hidden: show_hidden,
                            directories_only: false,
                            cursor: None,
                            limit: MENTION_DIR_PAGE_LIMIT,
                        },
                    ) {
                        Ok(launcher_client::WorkspaceResult::DirectoryPage {
                            path,
                            entries,
                            next_cursor,
                            ..
                        }) => {
                            let entries = entries
                                .into_iter()
                                .map(|entry| {
                                    let mut full = entry.absolute_path.to_string_lossy().into_owned();
                                    if entry.is_dir && !full.ends_with('/') {
                                        full.push('/');
                                    }
                                    FileEntry {
                                        path: full,
                                        is_dir: entry.is_dir,
                                    }
                                })
                                .collect();
                            Ok(MentionDirListing {
                                resolved_dir: path,
                                entries,
                                truncated: next_cursor.is_some(),
                            })
                        }
                        Ok(_) => Err("unexpected daemon response for directory listing".to_owned()),
                        Err(error) => Err(error.to_string()),
                    }
                })
                .await;
            launcher
                .update(cx, |launcher, cx| {
                    if !launcher.server.accepts(&origin) {
                        return;
                    }
                    let state = match result {
                        Ok(listing) => MentionDirState::Ready(listing),
                        Err(error) => MentionDirState::Failed(error),
                    };
                    launcher.mention_dirs.insert(key, state);
                    launcher.mention_dirs_generation =
                        launcher.mention_dirs_generation.wrapping_add(1);
                    launcher.composer_autocomplete.results.borrow_mut().take();
                    cx.notify();
                })
                .ok();
        })
        .detach();
    }

    fn refresh_mention_files(&mut self, project_path: PathBuf, cx: &mut Context<Self>) {
        match self
            .mention_requests
            .read(&mut self.mention_files, &project_path)
        {
            Query::Ready(files) => {
                if !Arc::ptr_eq(&self.mention_file_index, &files) {
                    self.mention_file_index = Arc::clone(&files);
                    self.mention_file_index_generation =
                        self.mention_file_index_generation.wrapping_add(1);
                }
                self.mention_file_index_path = Some(project_path);
                self.mention_file_index_loading = false;
            }
            Query::Pending => {
                self.mention_file_index_loading = true;
                if self.mention_file_index_path.as_ref() != Some(&project_path) {
                    self.mention_file_index = Arc::new(Vec::new());
                    self.mention_file_index_generation =
                        self.mention_file_index_generation.wrapping_add(1);
                    self.mention_file_index_path = None;
                }
            }
            Query::Missing(token) => {
                self.mention_file_index_loading = true;
                if self.mention_file_index_path.as_ref() != Some(&project_path) {
                    self.mention_file_index = Arc::new(Vec::new());
                    self.mention_file_index_generation =
                        self.mention_file_index_generation.wrapping_add(1);
                    self.mention_file_index_path = None;
                }
                let path = project_path.clone();
                let origin = self.server.applied_connection();
                cx.spawn(async move |launcher, cx| {
                    let client = origin.client.clone();
                    let result = cx
                        .background_executor()
                        .spawn(async move {
                            let workspace = launcher_client::WorkspaceClient::new(client);
                            match workspace.request(
                                launcher_client::WorkspaceOperation::ListProjectFiles {
                                    root: path,
                                    cap: FILE_INDEX_CAP,
                                },
                            ) {
                                Ok(launcher_client::WorkspaceResult::ProjectFiles { entries }) => {
                                    Ok(entries)
                                }
                                Ok(_) => {
                                    Err("unexpected daemon response for project files".to_owned())
                                }
                                Err(error) => Err(error.to_string()),
                            }
                        })
                        .await;
                    launcher
                        .update(cx, |launcher, cx| {
                            if !launcher.server.accepts(&origin) {
                                launcher.mention_files.abandon(token);
                                return;
                            }
                            let deferred = launcher.mention_requests.finish(&token);
                            let accepted = match result {
                                Ok(files) => launcher.mention_files.fulfill(token, files),
                                Err(error) => {
                                    let mut event = launcher_diagnostics::Event::new(
                                        "autocomplete.list_files_failed",
                                    );
                                    event.describe(&error);
                                    event.warn();
                                    launcher.mention_files.abandon(token);
                                    false
                                }
                            };
                            if let Some(next) = deferred
                                && launcher.selected_workspace_path() == Some(next.as_path())
                            {
                                if has_file_mention(launcher.composer.read(cx).content(cx)) {
                                    launcher.refresh_mention_files(next, cx);
                                } else {
                                    // The @ was removed while the refresh was queued.
                                    // A later @ must request a fresh index.
                                    launcher.clear_mention_file_index();
                                }
                                cx.notify();
                            } else if launcher.selected_workspace_path()
                                == Some(project_path.as_path())
                            {
                                if accepted {
                                    launcher.refresh_mention_files(project_path, cx);
                                } else {
                                    launcher.mention_file_index_loading = false;
                                }
                                cx.notify();
                            }
                        })
                        .ok();
                })
                .detach();
            }
        }
    }

    /// Invalidate both indexes and re-request those the current draft needs.
    pub(super) fn invalidate_composer_sources(&mut self, cx: &mut Context<Self>) {
        if let Some(path) = self
            .selected_workspace_path()
            .map(std::path::Path::to_path_buf)
        {
            let provider = self.active_composer_provider();
            let binary_override = self
                .server
                .state
                .provider_binary_overrides
                .get(&provider)
                .cloned();
            self.slash_commands
                .invalidate(&(provider, path.clone(), binary_override));
            self.mention_files.invalidate(&path);
        }
        self.mention_dirs.clear();
        self.mention_dirs_generation = self.mention_dirs_generation.wrapping_add(1);
        self.composer_autocomplete.results.borrow_mut().take();
        self.refresh_composer_sources(cx);
        self.prepare_file_mentions(cx);
    }

    /// The trigger under the composer's caret, reconciled with the popup's
    /// cross-frame state. `None` while the composer is unfocused, the token is
    /// dismissed, or there is nothing to complete.
    fn composer_trigger(&self, window: &Window, cx: &App) -> Option<Trigger> {
        let input = self.composer.read(cx);
        let trigger = if input.focus().is_focused(window) {
            composer_complete::detect_trigger(input.content(cx), input.cursor(cx))
        } else {
            None
        };
        let ui = &self.composer_autocomplete;
        if *ui.token.borrow() != trigger {
            *ui.token.borrow_mut() = trigger.clone();
            // A different token renumbers the rows: the keyboard cursor and a
            // standing dismissal both describe the previous list.
            ui.highlight.set(0);
            ui.dismissed.set(false);
            ui.scroll.scroll_to_item(0);
        }
        if ui.dismissed.get() {
            return None;
        }
        trigger
    }

    /// The filtered rows for `trigger`, shared by the popup body, the keyboard
    /// cursor and `enter` so an index always means the same row everywhere.
    fn autocomplete_rows(&self, trigger: &Trigger) -> Rc<Vec<AutocompleteRow>> {
        let file_mode = (trigger.kind == TriggerKind::File)
            .then(|| parse_file_mention_query(&trigger.query));
        let (generation, git) = match trigger.kind {
            TriggerKind::Command | TriggerKind::Skill => {
                (self.slash_command_index_generation, self.git_commands())
            }
            TriggerKind::File => match &file_mode {
                Some(FileMentionMode::Absolute { .. }) => {
                    (self.mention_dirs_generation, GitCommands::default())
                }
                _ => (self.mention_file_index_generation, GitCommands::default()),
            },
        };
        {
            let memo = self.composer_autocomplete.results.borrow();
            if let Some(memo) = memo.as_ref().filter(|memo| {
                memo.kind == trigger.kind
                    && memo.query == trigger.query
                    && memo.generation == generation
                    && memo.git == git
            }) {
                return memo.rows.clone();
            }
        }
        let mut matcher = self.composer_autocomplete.matcher.borrow_mut();
        let rows = match trigger.kind {
            TriggerKind::Command => composer_complete::filter_commands(
                &self.slash_command_index,
                &trigger.query,
                &mut matcher,
            )
            .into_iter()
            .filter(|scored| git.includes(&scored.item))
            .map(AutocompleteRow::Command)
            .collect::<Vec<_>>(),
            TriggerKind::Skill => {
                let skills: Vec<SlashCommand> = self
                    .slash_command_index
                    .iter()
                    .filter(|cmd| cmd.scope == CommandScope::Skill)
                    .cloned()
                    .collect();
                composer_complete::filter_commands(&skills, &trigger.query, &mut matcher)
                    .into_iter()
                    .map(AutocompleteRow::Command)
                    .collect::<Vec<_>>()
            }
            TriggerKind::File => match file_mode {
                Some(FileMentionMode::Absolute {
                    dir,
                    filter,
                    show_hidden,
                }) => {
                    let (mut rows, loading_dir, initial_dir) =
                        match self.mention_dirs.get(&(dir.clone(), show_hidden)) {
                            Some(MentionDirState::Ready(listing)) => (
                                filter_directory_entries(&listing.entries, &filter, &mut matcher)
                                    .into_iter()
                                    .map(|scored| AutocompleteRow::File {
                                        scored,
                                        drill_into_dir: true,
                                    })
                                    .collect::<Vec<_>>(),
                                false,
                                Some(listing.resolved_dir.clone()),
                            ),
                            Some(MentionDirState::Loading) => (Vec::new(), true, None),
                            Some(MentionDirState::Failed(_)) | None => (
                                Vec::new(),
                                false,
                                self.selected_workspace_path().map(Path::to_owned),
                            ),
                        };
                    if rows.is_empty() && !loading_dir {
                        rows.push(AutocompleteRow::BrowseFiles {
                            absolute: true,
                            initial_dir,
                        });
                    }
                    rows
                }
                _ => {
                    let mut rows = composer_complete::filter_files(
                        &self.mention_file_index,
                        &trigger.query,
                        &mut matcher,
                    )
                    .into_iter()
                    .map(|scored| AutocompleteRow::File {
                        scored,
                        drill_into_dir: false,
                    })
                    .collect::<Vec<_>>();
                    if rows.is_empty() && !self.mention_file_index_loading {
                        rows.push(AutocompleteRow::BrowseFiles {
                            absolute: false,
                            initial_dir: self.selected_workspace_path().map(Path::to_owned),
                        });
                    }
                    rows
                }
            },
        };
        let rows = Rc::new(rows);
        *self.composer_autocomplete.results.borrow_mut() = Some(ResultsMemo {
            kind: trigger.kind,
            query: trigger.query.clone(),
            generation,
            git,
            rows: rows.clone(),
        });
        rows
    }

    fn open_mention_host_picker(
        &mut self,
        trigger_range: std::ops::Range<usize>,
        absolute: bool,
        initial_dir: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        self.composer_autocomplete.dismissed.set(true);
        let owner = self.selected_composer_draft_key();
        let start_dir = initial_dir.or_else(|| self.selected_workspace_path().map(Path::to_owned));
        let mut pending_range = Some(trigger_range);
        self.pick_host_path_with_kind(
            HostPickerMode::Attachment,
            start_dir,
            cx,
            move |this, picked_path, is_dir, cx| {
                if this.selected_composer_draft_key() != owner {
                    return;
                }
                let mut formatted = if !absolute
                    && let Some(workspace) = this.selected_workspace_path()
                    && let Ok(rel) = picked_path.strip_prefix(workspace)
                    && !rel.as_os_str().is_empty()
                {
                    rel.to_string_lossy().replace('\\', "/")
                } else {
                    picked_path.to_string_lossy().into_owned()
                };
                if is_dir && !formatted.ends_with('/') && !formatted.ends_with('\\') {
                    formatted.push('/');
                }
                let replace_range = pending_range.take().and_then(|range| {
                    let content = this.composer.read(cx).content(cx);
                    (range.start <= range.end
                        && range.end <= content.len()
                        && content.is_char_boundary(range.start)
                        && content.is_char_boundary(range.end))
                    .then_some(range)
                });
                if formatted.chars().any(char::is_whitespace) {
                    if let Some(range) = replace_range {
                        this.composer.update(cx, |input, cx| {
                            input.replace_range(range, "", cx);
                        });
                    }
                    this.insert_source(super::composer::paths::Source::Host(picked_path), cx);
                } else {
                    let insert = format!("@{formatted} ");
                    this.composer.update(cx, |input, cx| {
                        if let Some(range) = replace_range {
                            input.replace_range(range, &insert, cx);
                        } else {
                            let cursor = input.cursor(cx);
                            input.replace_range(cursor..cursor, &insert, cx);
                        }
                    });
                }
                cx.notify();
            },
        );
    }

    pub(super) fn move_autocomplete_highlight(
        &mut self,
        key: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(trigger) = self.composer_trigger(window, cx) else {
            return;
        };
        let rows = self.autocomplete_rows(&trigger);
        let ui = &self.composer_autocomplete;
        let current = ui.highlight.get().min(rows.len().saturating_sub(1));
        let Some(next) = next_picker_highlight(Some(current), rows.len(), key) else {
            return;
        };
        ui.highlight.set(next);
        ui.scroll.scroll_to_item(next);
        cx.notify();
    }

    /// Insert the chosen row over the trigger token. `index` comes from a
    /// click; `None` is the keyboard path, which takes the drawn cursor and
    /// defaults to the first row so `enter` works the moment the popup opens.
    pub(super) fn accept_autocomplete(
        &mut self,
        index: Option<usize>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(trigger) = self.composer_trigger(window, cx) else {
            return;
        };
        let rows = self.autocomplete_rows(&trigger);
        let index = index.unwrap_or_else(|| {
            self.composer_autocomplete
                .highlight
                .get()
                .min(rows.len().saturating_sub(1))
        });
        let Some(row) = rows.get(index) else {
            return;
        };
        match row {
            AutocompleteRow::BrowseFiles {
                absolute,
                initial_dir,
            } => {
                self.open_mention_host_picker(
                    trigger.range,
                    *absolute,
                    initial_dir.clone(),
                    cx,
                );
                return;
            }
            AutocompleteRow::Command(scored) => {
                let composer_text = composer_complete::command_composer_text(&scored.item);
                let insert = format!("{composer_text} ");
                if trigger.kind == TriggerKind::Command {
                    let mut submission = self.composer.read(cx).content(cx).to_owned();
                    submission.replace_range(trigger.range.clone(), &insert);
                    if self.execute_local_composer_command(&submission, true, cx) {
                        return;
                    }
                }
                self.composer.update(cx, |input, cx| {
                    input.replace_range(trigger.range.clone(), &insert, cx);
                });
            }
            AutocompleteRow::File {
                scored,
                drill_into_dir,
            } => {
                if *drill_into_dir && scored.item.is_dir {
                    let insert = format!("@{}", scored.item.path);
                    self.composer.update(cx, |input, cx| {
                        input.replace_range(trigger.range.clone(), &insert, cx);
                    });
                    self.prepare_file_mentions(cx);
                } else if *drill_into_dir && scored.item.path.chars().any(char::is_whitespace) {
                    let picked = PathBuf::from(scored.item.path.trim_end_matches('/'));
                    self.composer.update(cx, |input, cx| {
                        input.replace_range(trigger.range.clone(), "", cx);
                    });
                    self.insert_source(super::composer::paths::Source::Host(picked), cx);
                } else {
                    let insert = format!("@{} ", scored.item.path);
                    self.composer.update(cx, |input, cx| {
                        input.replace_range(trigger.range.clone(), &insert, cx);
                    });
                }
            }
        }
        cx.notify();
    }

    pub(super) fn dismiss_autocomplete(&mut self, cx: &mut Context<Self>) {
        self.composer_autocomplete.dismissed.set(true);
        cx.notify();
    }

    /// The popup, anchored above the composer card, or `None` when idle.
    ///
    /// Reads only the prefetched indexes — discovery never runs on a frame.
    pub(super) fn render_composer_autocomplete(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<(AnyElement, bool)> {
        let trigger = self.composer_trigger(window, cx)?;
        let file_mode = (trigger.kind == TriggerKind::File)
            .then(|| parse_file_mention_query(&trigger.query));
        let rows = self.autocomplete_rows(&trigger);
        let (loading, abs_error, abs_resolved_dir, abs_truncated) = match trigger.kind {
            TriggerKind::Command | TriggerKind::Skill => {
                (self.slash_command_index_loading, None, None, false)
            }
            TriggerKind::File => match &file_mode {
                Some(FileMentionMode::Absolute {
                    dir, show_hidden, ..
                }) => match self.mention_dirs.get(&(dir.clone(), *show_hidden)) {
                    Some(MentionDirState::Loading) => (true, None, None, false),
                    Some(MentionDirState::Ready(listing)) => (
                        false,
                        None,
                        Some(listing.resolved_dir.clone()),
                        listing.truncated,
                    ),
                    Some(MentionDirState::Failed(err)) => {
                        (false, Some(err.clone()), None, false)
                    }
                    None => (false, None, None, false),
                },
                _ => (self.mention_file_index_loading, None, None, false),
            },
        };
        let at_limit = trigger.kind == TriggerKind::File
            && !loading
            && matches!(file_mode, Some(FileMentionMode::Relative))
            && self.mention_file_index.len() >= FILE_INDEX_CAP;
        if rows.is_empty() && !loading && !at_limit {
            return None;
        }
        // The probe records during paint, so the first frame a composer ever
        // draws has no bounds yet; the popup appears one frame later.
        let card_bounds = self.composer_autocomplete.card_bounds.get()?;
        let theme = Theme::current(cx);
        let highlight = self
            .composer_autocomplete
            .highlight
            .get()
            .min(rows.len().saturating_sub(1));

        let header = self.render_autocomplete_header(
            &trigger,
            file_mode.as_ref(),
            abs_resolved_dir.as_deref(),
            &theme,
        );

        let only_browse_row = rows.len() == 1
            && matches!(rows.first(), Some(AutocompleteRow::BrowseFiles { .. }));
        let show_browse_footer = trigger.kind == TriggerKind::File && !only_browse_row;
        let browse_footer_absolute = matches!(file_mode, Some(FileMentionMode::Absolute { .. }));
        let browse_footer_dir = match &file_mode {
            Some(FileMentionMode::Absolute { .. }) => {
                abs_resolved_dir.clone().or_else(|| self.selected_workspace_path().map(Path::to_owned))
            }
            _ => self.selected_workspace_path().map(Path::to_owned),
        };
        let trigger_range_for_footer = trigger.range.clone();

        let mut list = div()
            .id("composer-autocomplete-list")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.composer_autocomplete.scroll)
            .p(px(4.0));
        if loading && (rows.is_empty() || only_browse_row) {
            list = list.child(
                div()
                    .h(px(30.0))
                    .px(px(8.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .text_size(tokens::font::subhead())
                    .text_color(theme.text_tertiary)
                    .child(crate::ui::spinner(12.0, theme.text_tertiary))
                    .child(tr!("composer.loading_suggestions")),
            );
        } else {
            if let Some(error) = abs_error {
                list = list.child(
                    div()
                        .px(px(8.0))
                        .py(px(6.0))
                        .text_size(tokens::font::caption())
                        .text_color(theme.text_tertiary)
                        .truncate()
                        .child(error),
                );
            }
            for (index, row) in rows.iter().enumerate() {
                list = list.child(self.render_autocomplete_row(index, row, highlight, &theme, cx));
            }
        }

        Some((
            deferred(
                anchored()
                    .position(point(card_bounds.origin.x, card_bounds.origin.y - px(6.0)))
                    .anchor(Anchor::BottomLeft)
                    .snap_to_window_with_margin(px(8.0))
                    .child(
                        div()
                            .occlude()
                            .w(card_bounds.size.width)
                            .max_h(px(328.0))
                            .rounded(tokens::radius::md())
                            .border_1()
                            .border_color(theme.border_strong)
                            .bg(theme.raised)
                            .flex()
                            .flex_col()
                            .overflow_hidden()
                            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                                this.dismiss_autocomplete(cx);
                            }))
                            .child(header)
                            .when(!rows.is_empty() || loading, |popup| popup.child(list))
                            .when(at_limit || abs_truncated, |popup| {
                                popup.child(
                                    div()
                                        .flex_none()
                                        .px(px(12.0))
                                        .py(px(5.0))
                                        .border_t_1()
                                        .border_color(theme.border)
                                        .text_size(tokens::font::caption())
                                        .text_color(theme.text_tertiary)
                                        .child(if abs_truncated {
                                            tr!(
                                                "composer.file_index_limit",
                                                count = MENTION_DIR_PAGE_LIMIT
                                            )
                                        } else {
                                            tr!(
                                                "composer.file_index_limit",
                                                count = FILE_INDEX_CAP
                                            )
                                        }),
                                )
                            })
                            .when(show_browse_footer, |popup| {
                                let palette = theme.tag_palette(crate::theme::TagTone::Mention);
                                popup.child(
                                    div()
                                        .id("composer-autocomplete-browse-footer")
                                        .flex_none()
                                        .h(px(30.0))
                                        .px(px(10.0))
                                        .border_t_1()
                                        .border_color(theme.border)
                                        .bg(theme.surface)
                                        .hover(|s| s.bg(theme.overlay))
                                        .cursor_pointer()
                                        .flex()
                                        .items_center()
                                        .gap(px(7.0))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                this.open_mention_host_picker(
                                                    trigger_range_for_footer.clone(),
                                                    browse_footer_absolute,
                                                    browse_footer_dir.clone(),
                                                    cx,
                                                );
                                            }),
                                        )
                                        .child(icon("icons/folder-open.svg", 12.5, palette.icon))
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .truncate()
                                                .text_size(tokens::font::caption())
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(theme.text_secondary)
                                                .child(tr!("composer.browse_any_path")),
                                        )
                                        .child(icon(
                                            "icons/chevron-right.svg",
                                            11.0,
                                            theme.text_ghost,
                                        )),
                                )
                            }),
                    ),
            )
            .with_priority(1)
            .into_any_element(),
            !rows.is_empty(),
        ))
    }

    fn render_autocomplete_header(
        &self,
        trigger: &Trigger,
        file_mode: Option<&FileMentionMode>,
        resolved_dir: Option<&Path>,
        theme: &Theme,
    ) -> AnyElement {
        let pill = |label: String, tone: crate::theme::TagTone| {
            let palette = theme.tag_palette(tone);
            div()
                .h(px(17.0))
                .px(px(6.0))
                .flex_none()
                .rounded(tokens::radius::xs())
                .bg(palette.bg)
                .border_1()
                .border_color(palette.border)
                .flex()
                .items_center()
                .text_size(tokens::font::caption())
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.text)
                .child(label)
        };
        let bar = div()
            .flex_none()
            .h(px(26.0))
            .px(px(10.0))
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.surface)
            .flex()
            .items_center()
            .gap(px(7.0));
        match trigger.kind {
            TriggerKind::Command => {
                let palette = theme.tag_palette(crate::theme::TagTone::CommandBuiltin);
                bar.child(icon("icons/command.svg", 11.5, palette.icon))
                    .child(
                        div()
                            .text_size(tokens::font::caption())
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text_secondary)
                            .child(tr!("composer.commands_header")),
                    )
                    .into_any_element()
            }
            TriggerKind::Skill => {
                let palette = theme.tag_palette(crate::theme::TagTone::Skill);
                bar.child(icon("icons/sparkle.svg", 11.5, palette.icon))
                    .child(pill(tr!("composer.skills_header"), crate::theme::TagTone::Skill))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(tokens::font::caption())
                            .text_color(theme.text_ghost)
                            .child(tr!("composer.skills_inline_hint")),
                    )
                    .into_any_element()
            }
            TriggerKind::File => match file_mode {
                Some(FileMentionMode::Absolute { dir, .. }) => {
                    let current_dir = resolved_dir
                        .map(|path| path.display().to_string())
                        .unwrap_or_else(|| dir.display().to_string());
                    bar.child(pill(
                        tr!("composer.path_absolute"),
                        crate::theme::TagTone::Mention,
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(tokens::font::caption())
                            .text_color(theme.text_tertiary)
                            .child(current_dir),
                    )
                    .into_any_element()
                }
                _ => bar
                    .child(pill(
                        tr!("composer.path_relative"),
                        crate::theme::TagTone::Mention,
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(tokens::font::caption())
                            .text_color(theme.text_ghost)
                            .child(tr!("composer.path_absolute_hint")),
                    )
                    .into_any_element(),
            },
        }
    }

    fn render_autocomplete_row(
        &self,
        index: usize,
        row: &AutocompleteRow,
        highlight: usize,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let highlighted = highlight == index;
        let base = div()
            .id(index)
            .h(px(30.0))
            .px(px(8.0))
            .rounded(tokens::radius::sm())
            .flex()
            .items_center()
            .gap(px(8.0))
            .cursor_pointer()
            .when(highlighted, |element| element.bg(theme.overlay_strong))
            .hover(|element| element.bg(theme.overlay))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    this.accept_autocomplete(Some(index), window, cx);
                }),
            );
        match row {
            AutocompleteRow::Command(scored) => {
                let command = &scored.item;
                let composer_text = composer_complete::command_composer_text(command);
                let tone = match command.scope {
                    composer_complete::CommandScope::Skill => crate::theme::TagTone::Skill,
                    composer_complete::CommandScope::Builtin
                    | composer_complete::CommandScope::Launcher => {
                        crate::theme::TagTone::CommandBuiltin
                    }
                    composer_complete::CommandScope::Project
                    | composer_complete::CommandScope::User => crate::theme::TagTone::CommandCustom,
                };
                let palette = theme.tag_palette(tone);
                let icon_path = match command.scope {
                    composer_complete::CommandScope::Skill => "icons/sparkle.svg",
                    composer_complete::CommandScope::Builtin
                    | composer_complete::CommandScope::Launcher => "icons/command.svg",
                    composer_complete::CommandScope::Project
                    | composer_complete::CommandScope::User => "icons/slash.svg",
                };
                // Positions index the bare name; the drawn sigil shifts every
                // byte range right by one.
                let name_ranges = highlight_byte_ranges(&command.name, &scored.positions, 0)
                    .into_iter()
                    .map(|range| range.start + 1..range.end + 1)
                    .collect();
                base.child(icon(icon_path, 12.0, palette.icon))
                    .child(
                        div()
                            .flex_none()
                            .max_w(px(260.0))
                            .truncate()
                            .text_size(tokens::font::subhead())
                            .text_color(theme.text)
                            .font_weight(FontWeight::MEDIUM)
                            .child(matched_text(composer_text, name_ranges, theme.accent)),
                    )
                    .when_some(command.argument_hint.clone(), |element, hint| {
                        element.child(
                            div()
                                .flex_none()
                                .text_size(tokens::font::subhead())
                                .text_color(theme.text_ghost)
                                .child(hint),
                        )
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(tokens::font::subhead())
                            .text_color(theme.text_tertiary)
                            .child(SharedString::from(
                                composer_complete::localized_command_description(command),
                            )),
                    )
                    .child(
                        div()
                            .h(px(18.0))
                            .px(px(6.0))
                            .flex_none()
                            .rounded(tokens::radius::xs())
                            .bg(palette.bg)
                            .border_1()
                            .border_color(palette.border)
                            .flex()
                            .items_center()
                            .text_size(tokens::font::caption())
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.text)
                            .child(command.scope.label()),
                    )
                    .into_any_element()
            }
            AutocompleteRow::File {
                scored,
                drill_into_dir,
            } => {
                let file = &scored.item;
                // The row draws basename then directory, but the positions
                // index the full path — each segment recovers its own ranges.
                // A directory's trailing slash stays with the basename, so a
                // match on it still paints.
                let trimmed_len = file.path.trim_end_matches('/').len();
                let name_start = file.path[..trimmed_len]
                    .rfind('/')
                    .map_or(0, |index| index + 1);
                let name = &file.path[name_start..];
                let parent = if name_start == 1 && file.path.starts_with('/') {
                    "/"
                } else {
                    &file.path[..name_start.saturating_sub(1)]
                };
                let name_char_offset = file.path[..name_start].chars().count();
                let icon_path = if file.is_dir {
                    "icons/folder.svg"
                } else {
                    super::right_panel::file_icon_for_path(&file.path)
                };
                let icon_color = if file.is_dir {
                    theme.tag_palette(crate::theme::TagTone::Folder).icon
                } else {
                    theme.tag_palette(crate::theme::TagTone::Mention).icon
                };
                base.child(icon(icon_path, 13.0, icon_color))
                    .child(
                        div()
                            .flex_none()
                            .max_w(px(300.0))
                            .truncate()
                            .text_size(tokens::font::subhead())
                            .text_color(theme.text)
                            .child(matched_text(
                                name.to_owned(),
                                highlight_byte_ranges(name, &scored.positions, name_char_offset),
                                theme.accent,
                            )),
                    )
                    .when(!parent.is_empty(), |element| {
                        element.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(tokens::font::subhead())
                                .text_color(theme.text_ghost)
                                .child(matched_text(
                                    parent.to_owned(),
                                    highlight_byte_ranges(parent, &scored.positions, 0),
                                    theme.accent,
                                )),
                        )
                    })
                    .when(*drill_into_dir && file.is_dir, |element| {
                        element.child(icon("icons/chevron-right.svg", 11.5, theme.text_ghost))
                    })
                    .into_any_element()
            }
            AutocompleteRow::BrowseFiles { .. } => {
                let palette = theme.tag_palette(crate::theme::TagTone::Mention);
                base.child(icon("icons/folder-open.svg", 13.0, palette.icon))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(tokens::font::subhead())
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child(tr!("composer.browse_any_path")),
                    )
                    .child(icon("icons/chevron-right.svg", 11.5, theme.text_ghost))
                    .into_any_element()
            }
        }
    }
}

/// Text with the fuzzy-matched byte ranges lifted to the accent colour and a
/// semibold weight, the runs tiling the string exactly. `ranges` are sorted
/// and non-overlapping, as [`highlight_byte_ranges`] returns them.
fn matched_text(text: String, ranges: Vec<std::ops::Range<usize>>, accent: Hsla) -> StyledText {
    let highlight = HighlightStyle {
        color: Some(accent),
        font_weight: Some(FontWeight::SEMIBOLD),
        ..Default::default()
    };
    StyledText::new(text).with_highlights(ranges.into_iter().map(|range| (range, highlight)))
}

/// The probe recording the composer card's bounds for the popup's anchor.
/// `inset_0` so it reports the border box, not the padded content box.
pub(super) fn composer_card_bounds_probe(
    cell: Rc<Cell<Option<Bounds<Pixels>>>>,
) -> impl IntoElement {
    canvas(
        move |bounds: Bounds<Pixels>, _, _| cell.set(Some(bounds)),
        |_, _, _, _| (),
    )
    .absolute()
    .inset_0()
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_mention_tokens_need_a_file_scan() {
        for draft in ["", "explain this", "/help", "email me@example.com"] {
            assert!(!super::has_file_mention(draft));
        }
        for draft in [
            "@",
            "@/Users/test",
            "see @src/lib.rs later",
            "看看@src/lib.rs",
            "文档\n@中文",
            "a\u{3000}@file",
        ] {
            assert!(super::has_file_mention(draft));
        }
    }

    #[test]
    fn file_mention_query_switches_to_absolute_mode_on_leading_slash_or_tilde() {
        assert_eq!(
            super::parse_file_mention_query(""),
            super::FileMentionMode::Relative
        );
        assert_eq!(
            super::parse_file_mention_query("src/app.rs"),
            super::FileMentionMode::Relative
        );
        assert_eq!(
            super::parse_file_mention_query("/"),
            super::FileMentionMode::Absolute {
                dir: std::path::PathBuf::from("/"),
                filter: String::new(),
                show_hidden: false,
            }
        );
        assert_eq!(
            super::parse_file_mention_query("/Users/lak"),
            super::FileMentionMode::Absolute {
                dir: std::path::PathBuf::from("/Users"),
                filter: "lak".into(),
                show_hidden: false,
            }
        );
        assert_eq!(
            super::parse_file_mention_query("/Users/lakphy/.z"),
            super::FileMentionMode::Absolute {
                dir: std::path::PathBuf::from("/Users/lakphy"),
                filter: ".z".into(),
                show_hidden: true,
            }
        );
        assert_eq!(
            super::parse_file_mention_query("~/Desk"),
            super::FileMentionMode::Absolute {
                dir: std::path::PathBuf::from("~"),
                filter: "Desk".into(),
                show_hidden: false,
            }
        );
    }

    /// The popup renders on every keystroke frame; discovery walks the
    /// filesystem and forks subprocesses. The two must never meet: everything
    /// the render path shows comes from the prefetched indexes.
    #[test]
    fn the_autocomplete_render_path_does_no_filesystem_work() {
        let source = include_str!("./autocomplete.rs");
        let start = source
            .find("\n    fn composer_trigger(")
            .expect("composer_trigger must exist");
        let end = source
            .find("\n/// The probe recording")
            .expect("probe marker must exist");
        let render_paths = &source[start..end];
        for forbidden in [
            "discover_slash_commands(",
            "list_project_files(",
            "std::fs",
            "Command::new",
            "read_dir",
        ] {
            assert!(
                !render_paths.contains(forbidden),
                "the render path must not call `{forbidden}`; \
                 discovery belongs in refresh_composer_sources"
            );
        }
    }
}
