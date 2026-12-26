//! Preferences and window layout are owned by the application. Neither
//! document contains host data or depends on a live daemon connection.
use super::{
    default_app_settings_path, default_data_directory, quit_worker, to_io_error,
    with_quit_deadline, write_json_atomically, write_json_if_current,
};
use crate::DaemonExposureSettings;
use launcher_protocol::{i18n::AppLanguage, model::FavoriteModel, theme::ThemePreference};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use uuid::Uuid;

const APP_STATE_VERSION: u32 = 1;

pub const DEFAULT_SIDEBAR_WIDTH: f32 = 252.0;
pub const DEFAULT_RIGHT_PANEL_WIDTH: f32 = 460.0;

/// How the desktop groups task history in the sidebar.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SidebarGrouping {
    Project,
    #[default]
    Updated,
}

/// Direction of task history inside the sidebar's current grouping.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SidebarOrdering {
    #[default]
    Newest,
    Oldest,
}

fn default_sidebar_visibility() -> bool {
    true
}

fn default_right_panel_visibility() -> bool {
    false
}

fn default_sidebar_width() -> f32 {
    DEFAULT_SIDEBAR_WIDTH
}

fn default_right_panel_width() -> f32 {
    DEFAULT_RIGHT_PANEL_WIDTH
}

/// Last observed main-window frame in logical pixels. GPUI window bounds are
/// relative to the display the window sits on, so the frame only means
/// something together with `display` — the stable display UUID (Zed persists
/// the same pair; display *ids* renumber across reboots and replugs). While
/// the window is maximized or fullscreen these bounds keep the floating frame
/// the window returns to, not the screen-filling one.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub struct PersistedWindowState {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    #[serde(default)]
    pub maximized: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<Uuid>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct AppSettings {
    pub favorite_models: Vec<FavoriteModel>,
    pub theme: ThemePreference,
    pub language: AppLanguage,
    /// Base text size for the interface, in pixels: chrome and prose are
    /// authored against the 14px default and scale from it. Hand-edited
    /// values are clamped when applied.
    pub ui_font_size: f32,
    /// Text size for code surfaces — the file editor, diffs, code blocks,
    /// and tool output — in pixels. Hand-edited values are clamped when
    /// applied.
    pub code_font_size: f32,
    pub render_math: bool,
    pub daemon_exposure: DaemonExposureSettings,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            favorite_models: Vec::new(),
            theme: ThemePreference::System,
            language: AppLanguage::default(),
            ui_font_size: DEFAULT_UI_FONT_SIZE,
            code_font_size: DEFAULT_CODE_FONT_SIZE,
            render_math: true,
            daemon_exposure: DaemonExposureSettings::default(),
        }
    }
}

pub const DEFAULT_UI_FONT_SIZE: f32 = 14.0;
pub const DEFAULT_CODE_FONT_SIZE: f32 = 13.0;

/// Bounds a possibly hand-edited font size to something the layout survives.
fn sanitized_font_size(size: f32, fallback: f32) -> f32 {
    if size.is_finite() {
        size.clamp(9.0, 24.0)
    } else {
        fallback
    }
}

pub fn sanitized_ui_font_size(size: f32) -> f32 {
    sanitized_font_size(size, DEFAULT_UI_FONT_SIZE)
}

pub fn sanitized_code_font_size(size: f32) -> f32 {
    sanitized_font_size(size, DEFAULT_CODE_FONT_SIZE)
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct AppState {
    app_state_version: u32,
    #[serde(default = "default_sidebar_visibility")]
    sidebar_visible: bool,
    #[serde(default = "default_right_panel_visibility")]
    right_panel_visible: bool,
    #[serde(default = "default_sidebar_width")]
    sidebar_width: f32,
    #[serde(default)]
    sidebar_grouping: SidebarGrouping,
    #[serde(default)]
    sidebar_ordering: SidebarOrdering,
    #[serde(default = "default_right_panel_width")]
    right_panel_width: f32,
    /// Whether markdown files in the right panel open as a rendered preview
    /// instead of source. One global mode, not per file.
    #[serde(default)]
    markdown_preview: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    window_state: Option<PersistedWindowState>,
}

/// Application-wide preferences shared by all workspaces on this device.
#[derive(Clone, Debug, PartialEq)]
pub struct DevicePreferences {
    pub favorite_models: Vec<FavoriteModel>,
    pub theme: ThemePreference,
    pub language: AppLanguage,
    pub ui_font_size: f32,
    pub code_font_size: f32,
    pub render_math: bool,
    pub daemon_exposure: DaemonExposureSettings,
    pub sidebar_visible: bool,
    pub right_panel_visible: bool,
    pub sidebar_width: f32,
    pub sidebar_grouping: SidebarGrouping,
    pub sidebar_ordering: SidebarOrdering,
    pub right_panel_width: f32,
    /// Whether markdown files in the right panel open as a rendered preview
    /// instead of source. One global mode, not per file.
    pub markdown_preview: bool,
    pub window_state: Option<PersistedWindowState>,
}

impl Default for DevicePreferences {
    fn default() -> Self {
        Self::from_settings(AppSettings::default())
    }
}

impl DevicePreferences {
    fn from_settings(settings: AppSettings) -> Self {
        Self {
            favorite_models: settings.favorite_models,
            theme: settings.theme,
            language: settings.language,
            ui_font_size: sanitized_ui_font_size(settings.ui_font_size),
            code_font_size: sanitized_code_font_size(settings.code_font_size),
            render_math: settings.render_math,
            daemon_exposure: settings.daemon_exposure,
            sidebar_visible: true,
            right_panel_visible: false,
            sidebar_width: DEFAULT_SIDEBAR_WIDTH,
            sidebar_grouping: SidebarGrouping::Updated,
            sidebar_ordering: SidebarOrdering::Newest,
            right_panel_width: DEFAULT_RIGHT_PANEL_WIDTH,
            markdown_preview: false,
            window_state: None,
        }
    }

    fn app_settings(&self) -> AppSettings {
        AppSettings {
            favorite_models: self.favorite_models.clone(),
            theme: self.theme,
            language: self.language,
            ui_font_size: self.ui_font_size,
            code_font_size: self.code_font_size,
            render_math: self.render_math,
            daemon_exposure: self.daemon_exposure.clone(),
        }
    }

    fn app_state(&self) -> AppState {
        AppState {
            app_state_version: APP_STATE_VERSION,
            sidebar_visible: self.sidebar_visible,
            right_panel_visible: self.right_panel_visible,
            sidebar_width: self.sidebar_width,
            sidebar_grouping: self.sidebar_grouping,
            sidebar_ordering: self.sidebar_ordering,
            right_panel_width: self.right_panel_width,
            markdown_preview: self.markdown_preview,
            window_state: self.window_state,
        }
    }

    fn apply_app_state(&mut self, app_state: AppState) {
        self.sidebar_visible = app_state.sidebar_visible;
        self.right_panel_visible = app_state.right_panel_visible;
        self.sidebar_width = app_state.sidebar_width;
        self.sidebar_grouping = app_state.sidebar_grouping;
        self.sidebar_ordering = app_state.sidebar_ordering;
        self.right_panel_width = app_state.right_panel_width;
        self.markdown_preview = app_state.markdown_preview;
        self.window_state = app_state.window_state;
    }
}

fn default_app_state_path() -> PathBuf {
    default_data_directory().join("state.json")
}

fn read_app_state_file(path: &Path) -> Option<AppState> {
    let bytes = fs::read(path)
        .inspect_err(|error| {
            if error.kind() != io::ErrorKind::NotFound {
                launcher_diagnostics::failed("state.read_failed", error);
            }
        })
        .ok()?;
    let app_state = serde_json::from_slice::<AppState>(&bytes)
        .inspect_err(|_| {
            launcher_diagnostics::Event::new("state.invalid_json").warn();
        })
        .ok()?;
    (app_state.app_state_version == APP_STATE_VERSION).then_some(app_state)
}

// A completed quit snapshot can outlive the process between publication
// and sync_all. Only restore complete, owned preference documents. Never
// replace a newer hand edit, follow a symbolic link or replay a task here.
fn recover_preference(path: &Path, valid: impl FnOnce(&[u8]) -> bool) -> io::Result<()> {
    let staged = path.with_extension("json.quit");
    let metadata = match fs::symlink_metadata(&staged) {
        Ok(metadata) if metadata.is_file() => metadata,
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if !valid(&fs::read(&staged)?) {
        launcher_diagnostics::Event::new("preferences.recovery_invalid").warn();
        return Ok(());
    }
    if let Ok(current) = fs::symlink_metadata(path) {
        if !current.is_file() {
            return Ok(());
        }
        if current.modified()? > metadata.modified()? {
            return fs::remove_file(staged);
        }
    }
    fs::rename(staged, path)?;
    launcher_diagnostics::Event::new("preferences.recovered").emit();
    Ok(())
}

fn load_app_state(path: &Path) -> Option<AppState> {
    if let Err(error) = recover_preference(path, |bytes| {
        serde_json::from_slice::<AppState>(bytes)
            .is_ok_and(|s| s.app_state_version == APP_STATE_VERSION)
    }) {
        launcher_diagnostics::failed("state.recovery_failed", &error);
    }
    read_app_state_file(path)
}

/// Read just the last persisted frame. The desktop already has this value
/// on its startup device preferences when it constructs the main window.
pub fn load_window_state() -> Option<PersistedWindowState> {
    load_app_state(&default_app_state_path())?.window_state
}

// Both structs have serde defaults. Deserializing alone would silently
// generate a new listener token for a partial document such as "{}".
fn has_saved_token(bytes: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(bytes).is_ok_and(|value| {
        value
            .get("daemon_exposure")
            .and_then(|daemon| daemon.get("token"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|token| !token.trim().is_empty())
    })
}

fn read_app_settings_source(app_settings_path: &Path) -> io::Result<Option<(Vec<u8>, bool)>> {
    let recovered = recover_preference(app_settings_path, |bytes| {
        has_saved_token(bytes) && serde_json::from_slice::<AppSettings>(bytes).is_ok()
    });
    match fs::read(app_settings_path) {
        Ok(bytes) => {
            if let Err(error) = recovered {
                launcher_diagnostics::failed("settings.recovery_failed", &error);
            }
            return Ok(Some((bytes, true)));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => recovered?,
        Err(error) => return Err(error),
    }
    let path = app_settings_path.with_file_name("settings.json");
    match fs::read(path) {
        Ok(bytes) => Ok(Some((bytes, false))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Load the app-owned launch settings before the managed daemon starts.
/// Missing settings are initialized immediately so its bearer token remains
/// stable between this process launch and the later UI state load.
pub fn load_or_create_app_settings() -> io::Result<AppSettings> {
    let path = default_app_settings_path();
    let (settings, needs_write) = read_settings(&path)?;
    if needs_write {
        write_json_atomically(&path, &settings)?;
    }
    Ok(settings)
}

fn read_settings(path: &Path) -> io::Result<(AppSettings, bool)> {
    let source = read_app_settings_source(path)?;
    let loaded_from_primary = source.as_ref().is_some_and(|(_, primary)| *primary);
    let token_was_persisted = source
        .as_ref()
        .is_some_and(|(bytes, _)| has_saved_token(bytes));
    let mut settings: AppSettings = source
        .map(|(bytes, _)| serde_json::from_slice::<AppSettings>(&bytes).map_err(to_io_error))
        .transpose()?
        .unwrap_or_default();
    let generated_token = settings.daemon_exposure.ensure_token();
    Ok((
        settings,
        !loaded_from_primary || !token_was_persisted || generated_token,
    ))
}

/// A quit recovery copy must be visible even if GPUI ends the process while
/// sync_all is still waiting on disk. Only publish a complete, private file.
/// This protects a normal process exit, not a power loss before the sync.
fn write_quit_recovery(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let data = serde_json::to_vec_pretty(value).map_err(to_io_error)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = path.with_file_name(format!(".{}.tmp", Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(&temporary)?;
    if let Err(error) = file
        .write_all(&data)
        .and_then(|_| fs::rename(&temporary, path))
    {
        drop(file);
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    file.sync_all()
}

#[derive(Default)]
struct PreferenceWriter {
    closing: AtomicBool,
    writer: Mutex<()>,
}

struct Preferences {
    settings: Option<(PathBuf, AppSettings)>,
    state: (PathBuf, AppState),
    writes: Arc<PreferenceWriter>,
}

impl Preferences {
    fn write(self) -> io::Result<()> {
        let _writer = self.writes.writer.lock();
        let current = || !self.writes.closing.load(Ordering::Acquire);
        if !current() {
            return Ok(());
        }
        let settings = match self.settings {
            Some((path, settings)) => write_json_if_current(&path, &settings, current),
            None => Ok(()),
        };
        // An older write stuck syncing app.json must never start publishing
        // stale state.json after the quit snapshot has been staged.
        if !current() {
            return settings;
        }
        settings.and(write_json_if_current(&self.state.0, &self.state.1, current))
    }

    fn finish(self) -> impl Future<Output = io::Result<()>> {
        // Don't serialize two sync_all calls inside GPUI's quit budget. Publish
        // complete restart candidates before waiting for a prior writer.
        // Dropping the quit future only stops waiting for them.
        self.writes.closing.store(true, Ordering::Release);
        let writes = self.writes.clone();
        let settings = quit_worker(move || match self.settings {
            Some((path, settings)) => finish_file(&path, &settings, &writes),
            None => Err(io::Error::other(
                "not overwriting unreadable desktop settings",
            )),
        });
        let window = quit_worker(move || finish_file(&self.state.0, &self.state.1, &self.writes));
        async move { settings.await.and(window.await) }
    }
}

fn finish_file(path: &Path, value: &impl Serialize, writes: &PreferenceWriter) -> io::Result<()> {
    let staged = path.with_extension("json.quit");
    write_quit_recovery(&staged, value)?;
    let _writer = writes.writer.lock();
    fs::rename(staged, path)
}

/// The application owns one writer, independent of every host's task
/// queue. A stuck RPC cannot delay preference saves or their recovery.
pub struct DeviceStore {
    settings_path: Option<PathBuf>,
    state_path: PathBuf,
    writes: Arc<PreferenceWriter>,
    wake: Option<smol::channel::Sender<()>>,
    in_flight: Option<smol::channel::Receiver<io::Result<()>>>,
    last_submitted: Option<DevicePreferences>,
    pending: bool,
    retry_at: Option<Instant>,
    failures: u32,
}

impl DeviceStore {
    /// Open once at application startup, even when the first host is offline.
    pub fn open() -> (Self, DevicePreferences) {
        Self::open_at(default_app_settings_path(), default_app_state_path())
    }

    pub(super) fn open_at(
        settings_path: PathBuf,
        state_path: PathBuf,
    ) -> (Self, DevicePreferences) {
        let mut initialized = true;
        let (settings_path, mut preferences) = match read_settings(&settings_path) {
            Ok((settings, needs_write)) => {
                if needs_write && let Err(error) = write_json_atomically(&settings_path, &settings)
                {
                    initialized = false;
                    launcher_diagnostics::failed("settings.initialize_failed", &error);
                }
                (
                    Some(settings_path),
                    DevicePreferences::from_settings(settings),
                )
            }
            Err(error) => {
                // Losing the listener token would lock out existing clients.
                // Keep layout writable, but never publish defaults over an
                // unreadable settings file, including during quit.
                launcher_diagnostics::failed("settings.load_failed", &error);
                (None, DevicePreferences::default())
            }
        };
        if let Some(layout) = load_app_state(&state_path) {
            preferences.apply_app_state(layout);
        } else if let Err(error) = write_json_atomically(&state_path, &preferences.app_state()) {
            initialized = false;
            launcher_diagnostics::failed("state.initialize_failed", &error);
        }
        let store = Self {
            settings_path,
            state_path,
            writes: Arc::default(),
            wake: None,
            in_flight: None,
            last_submitted: initialized.then(|| preferences.clone()),
            pending: false,
            retry_at: None,
            failures: 0,
        };
        (store, preferences)
    }

    pub fn set_save_wake(&mut self, wake: smol::channel::Sender<()>) {
        self.wake = Some(wake);
    }

    fn snapshot(&self, device: &DevicePreferences) -> Preferences {
        Preferences {
            settings: self
                .settings_path
                .as_ref()
                .map(|path| (path.clone(), device.app_settings())),
            state: (self.state_path.clone(), device.app_state()),
            writes: self.writes.clone(),
        }
    }

    pub fn save(&mut self, device: &DevicePreferences) -> io::Result<()> {
        self.pending = true;
        self.poll_saves(device)
    }

    pub fn poll_saves(&mut self, device: &DevicePreferences) -> io::Result<()> {
        if let Some(rx) = &self.in_flight {
            let result = match rx.try_recv() {
                Ok(result) => result,
                Err(smol::channel::TryRecvError::Empty) => return Ok(()),
                Err(smol::channel::TryRecvError::Closed) => {
                    Err(io::Error::other("preference writer stopped"))
                }
            };
            self.in_flight = None;
            if let Err(error) = result {
                self.pending = true;
                self.last_submitted = None;
                self.retry_at =
                    Some(Instant::now() + Duration::from_secs(1 << self.failures.min(5)));
                self.failures = self.failures.saturating_add(1);
                return Err(error);
            }
            self.failures = 0;
        }
        if !self.pending || self.retry_at.is_some_and(|at| at > Instant::now()) {
            return Ok(());
        }
        self.pending = false;
        self.retry_at = None;
        // Ordinary task edits must neither copy nor write an unchanged
        // device snapshot. Repeated edits during a save coalesce here.
        if self.last_submitted.as_ref() == Some(device) {
            return Ok(());
        }
        let snapshot = self.snapshot(device);
        self.last_submitted = Some(device.clone());
        let wake = self.wake.clone();
        let (reply, rx) = smol::channel::bounded(1);
        self.in_flight = Some(rx);
        smol::unblock(move || {
            let result = snapshot.write();
            let _ = reply.try_send(result);
            if let Some(wake) = wake {
                let _ = wake.try_send(());
            }
        })
        .detach();
        Ok(())
    }

    pub fn save_retry_delay(&self) -> Option<Duration> {
        self.retry_at
            .map(|at| at.saturating_duration_since(Instant::now()))
    }

    pub fn flush_on_quit(
        &self,
        device: &DevicePreferences,
    ) -> impl Future<Output = io::Result<()>> + use<> {
        with_quit_deadline(self.snapshot(device).finish())
    }
}

#[cfg(test)]
mod tests;
