#![recursion_limit = "256"]

rust_i18n::i18n!("locales", fallback = "en");

// rust-i18n expands locale data in a proc macro, which Cargo does not always
// discover as an input when only a YAML file changes. Keep explicit source
// dependencies so the watcher rebuilds the translation registry itself.
const _LOCALE_SOURCES: [&str; 3] = [
    include_str!("../locales/app.yml"),
    include_str!("../locales/zh-CN.yml"),
    include_str!("../locales/ja.yml"),
];

macro_rules! tr {
    ($key:expr) => {
        crate::i18n::translate($key)
    };
    ($key:expr, $($args:tt)*) => {
        rust_i18n::t!($key, $($args)*).into_owned()
    };
}

/// Borrow static translations on hot render paths; interpolation uses `tr!`
/// because formatted messages necessarily allocate.
macro_rules! tr_cow {
    ($key:literal) => {
        rust_i18n::t!($key)
    };
}

mod app;
mod assets;
mod browser;
mod computer_use;
pub mod daemon;
mod driver;
mod input;
mod md;
mod platform;
mod query;
mod review_diff;
#[cfg_attr(launcher_ghostty, path = "terminal/native.rs")]
mod terminal;
// The Alacritty grid backs the terminal only without Ghostty, a build cfg
// Cargo's dependency table cannot express.
#[cfg(launcher_ghostty)]
use alacritty_terminal as _;
mod theme;
mod ui;
mod updater;

pub use launcher_client::{
    command_env, composer_complete, git_branch, git_commit, i18n, identity, model, model_catalog,
    persistence, projectless, usage, usage_history, worktree,
};

use gpui::{
    App, AppContext as _, Application, Bounds, Menu, MenuItem, TitlebarOptions,
    WindowBackgroundAppearance, WindowBounds, WindowOptions, actions, point, px, size,
};

use crate::app::Launcher;
use crate::identity::{APP_ID, APP_NAME};
use crate::platform::key_binding;
actions!(
    launcher,
    [
        Quit,
        About,
        CloseWindow,
        NewSession,
        NewProject,
        OpenSettings,
        CheckForUpdates,
        ToggleSidebar,
        ToggleRightPanel,
        ToggleCommandPalette,
        OpenResumePicker,
        ToggleFpsCounter,
        NavigateBack,
        NavigateForward,
        SwitchTaskForward,
        SwitchTaskBackward,
        SelectFirstTask,
        SelectLastTask,
        ConfirmTaskSwitch,
        CancelTaskSwitch,
        FocusComposer,
        ToggleModelPicker,
        ToggleUsagePanel,
        SaveFile,
        CancelTurn,
        CopySelection,
        OpenFind,
        OpenFindReplace,
        CloseFind,
        FindNext,
        FindPrevious,
        ToggleFindCaseSensitive,
        ToggleFindWholeWord,
        ToggleFindRegex,
        ReplaceAllMatches,
        BrowserBack,
        BrowserForward,
        BrowserReload,
        BrowserHardReload,
        BrowserStop,
        BrowserDevtools,
        FocusBrowserAddress,
        BrowserAddressCancel,
        TerminalCopy,
        TerminalPaste,
        TerminalSelectAll,
        TerminalClear,
        TerminalZoomIn,
        TerminalZoomOut,
        TerminalZoomReset,
        TerminalNewTab,
        TerminalCloseTab,
        TerminalNextTab,
        TerminalPrevTab,
        TerminalSplitRight,
        TerminalSplitDown,
        TerminalTogglePaneZoom,
        TerminalFocusPaneLeft,
        TerminalFocusPaneRight,
        TerminalFocusPaneUp,
        TerminalFocusPaneDown,
        TerminalFocusPrevPane,
        TerminalFocusNextPane,
        TerminalResizePaneLeft,
        TerminalResizePaneRight,
        TerminalResizePaneUp,
        TerminalResizePaneDown,
        TerminalEqualizeSplits,
        TerminalSelectTab1,
        TerminalSelectTab2,
        TerminalSelectTab3,
        TerminalSelectTab4,
        TerminalSelectTab5,
        TerminalSelectTab6,
        TerminalSelectTab7,
        TerminalSelectTab8,
        TerminalSelectTab9,
        WebviewCopy,
        WebviewCut,
        WebviewPaste,
        WebviewSelectAll
    ]
);

/// Somewhere a focused native view can leave an action's bindings to GPUI.
#[cfg(any(target_os = "macos", test))]
pub(crate) trait ReserveShortcuts {
    fn reserve<A: gpui::Action>(&self);
}

#[cfg(target_os = "macos")]
impl ReserveShortcuts for gpui::NativeView {
    fn reserve<A: gpui::Action>(&self) {
        self.reserve_action::<A>();
    }
}

/// Offer Launcher's own chords to GPUI before a focused native view, which
/// otherwise sees every key equivalent first: a page binding ⌘K, or a
/// terminal program, must not swallow app navigation.
///
/// A reserved action's keys never reach the view, so only actions bound
/// solely to Command or Control chords belong here. `SwitchTaskForward`, for
/// one, is also bound to the bare arrows and would take them from every page
/// and shell; `reserved_shortcuts_are_all_chords` enforces the rule.
#[cfg(any(target_os = "macos", test))]
fn reserve_app_shortcuts(view: &impl ReserveShortcuts) {
    view.reserve::<Quit>();
    view.reserve::<CloseWindow>();
    view.reserve::<NewSession>();
    view.reserve::<NewProject>();
    view.reserve::<OpenSettings>();
    view.reserve::<ToggleSidebar>();
    view.reserve::<ToggleRightPanel>();
    view.reserve::<ToggleCommandPalette>();
    view.reserve::<ToggleFpsCounter>();
    view.reserve::<NavigateBack>();
    view.reserve::<NavigateForward>();
    view.reserve::<FocusComposer>();
    view.reserve::<ToggleModelPicker>();
    view.reserve::<ToggleUsagePanel>();
}

/// The page keeps its editing chords, so copy and paste act on its own
/// selection, and Escape, which also stops a load.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn reserve_browser_shortcuts(view: &impl ReserveShortcuts) {
    reserve_app_shortcuts(view);
    view.reserve::<BrowserBack>();
    view.reserve::<BrowserForward>();
    view.reserve::<BrowserReload>();
    view.reserve::<BrowserHardReload>();
    view.reserve::<BrowserDevtools>();
    view.reserve::<FocusBrowserAddress>();
}

/// Ghostty's own keymap is cleared down to editing and scrolling, so font
/// size and the tab and pane chords only work through GPUI; its editing
/// chords run the same Ghostty actions there, behind the session's
/// writability.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn reserve_terminal_shortcuts(view: &impl ReserveShortcuts) {
    reserve_app_shortcuts(view);
    view.reserve::<TerminalCopy>();
    view.reserve::<TerminalPaste>();
    view.reserve::<TerminalSelectAll>();
    view.reserve::<TerminalClear>();
    view.reserve::<TerminalZoomIn>();
    view.reserve::<TerminalZoomOut>();
    view.reserve::<TerminalZoomReset>();
    view.reserve::<TerminalNewTab>();
    view.reserve::<TerminalCloseTab>();
    view.reserve::<TerminalNextTab>();
    view.reserve::<TerminalPrevTab>();
    view.reserve::<TerminalSplitRight>();
    view.reserve::<TerminalSplitDown>();
    view.reserve::<TerminalTogglePaneZoom>();
    view.reserve::<TerminalFocusPaneLeft>();
    view.reserve::<TerminalFocusPaneRight>();
    view.reserve::<TerminalFocusPaneUp>();
    view.reserve::<TerminalFocusPaneDown>();
    view.reserve::<TerminalFocusPrevPane>();
    view.reserve::<TerminalFocusNextPane>();
    view.reserve::<TerminalResizePaneLeft>();
    view.reserve::<TerminalResizePaneRight>();
    view.reserve::<TerminalResizePaneUp>();
    view.reserve::<TerminalResizePaneDown>();
    view.reserve::<TerminalEqualizeSplits>();
    view.reserve::<TerminalSelectTab1>();
    view.reserve::<TerminalSelectTab2>();
    view.reserve::<TerminalSelectTab3>();
    view.reserve::<TerminalSelectTab4>();
    view.reserve::<TerminalSelectTab5>();
    view.reserve::<TerminalSelectTab6>();
    view.reserve::<TerminalSelectTab7>();
    view.reserve::<TerminalSelectTab8>();
    view.reserve::<TerminalSelectTab9>();
}

/// Every key binding Launcher registers, in precedence order.
fn init_key_bindings(cx: &mut App) {
    crate::input::init(cx);
    crate::ui::menu::init(cx);
    crate::app::init_composer_autocomplete(cx);
    crate::app::init_command_palette(cx);
    crate::app::init_commit_dialog_keys(cx);
    crate::app::init_goal_dialog_keys(cx);
    crate::app::init_image_preview_keys(cx);
    crate::app::init_provider_editor_keys(cx);
    crate::app::init_sidebar_keys(cx);
    crate::app::init_terminal_page_keys(cx);
    cx.bind_keys([
        // `secondary` is Command on macOS and Control elsewhere.
        key_binding("secondary-q", Quit, None, cx),
        key_binding("secondary-w", CloseWindow, None, cx),
        key_binding("secondary-n", NewSession, None, cx),
        key_binding("secondary-o", NewProject, None, cx),
        key_binding("secondary-,", OpenSettings, None, cx),
        key_binding("secondary-b", ToggleSidebar, None, cx),
        key_binding("secondary-shift-b", ToggleRightPanel, None, cx),
        key_binding("secondary-k", ToggleCommandPalette, None, cx),
        key_binding("secondary-alt-shift-f", ToggleFpsCounter, None, cx),
        key_binding("secondary-[", NavigateBack, Some("Launcher"), cx),
        key_binding("secondary-]", NavigateForward, Some("Launcher"), cx),
        key_binding("ctrl-tab", SwitchTaskForward, Some("Launcher"), cx),
        key_binding("ctrl-shift-tab", SwitchTaskBackward, Some("Launcher"), cx),
        key_binding("ctrl-escape", CancelTaskSwitch, Some("Launcher"), cx),
        key_binding("ctrl-shift-escape", CancelTaskSwitch, Some("Launcher"), cx),
        key_binding("down", SwitchTaskForward, Some("TaskSwitcher"), cx),
        key_binding("right", SwitchTaskForward, Some("TaskSwitcher"), cx),
        key_binding("up", SwitchTaskBackward, Some("TaskSwitcher"), cx),
        key_binding("left", SwitchTaskBackward, Some("TaskSwitcher"), cx),
        key_binding("home", SelectFirstTask, Some("TaskSwitcher"), cx),
        key_binding("end", SelectLastTask, Some("TaskSwitcher"), cx),
        key_binding("enter", ConfirmTaskSwitch, Some("TaskSwitcher"), cx),
        key_binding("escape", CancelTaskSwitch, Some("TaskSwitcher"), cx),
        key_binding("secondary-l", FocusComposer, None, cx),
        key_binding("secondary-/", ToggleModelPicker, None, cx),
        key_binding("secondary-u", ToggleUsagePanel, None, cx),
        key_binding("secondary-s", SaveFile, None, cx),
        key_binding("escape", CancelTurn, Some("Launcher"), cx),
        key_binding("secondary-c", CopySelection, Some("Launcher"), cx),
        // Find and replace in the right panel's file editor, on the
        // conventional VS Code bindings. The primary shortcut + G cycles matches from
        // the editor without moving focus to the bar.
        key_binding("secondary-f", OpenFind, Some("Launcher"), cx),
        // The text input's macOS-style Ctrl-F caret binding is more
        // specific than Launcher's root context. Reassert the platform
        // primary shortcut for inputs inside this window so Ctrl-F
        // remains find-in-page on Linux/Windows while Cmd-F keeps the
        // native behavior on macOS.
        key_binding("secondary-f", OpenFind, Some("Launcher > TextInput"), cx),
        key_binding("secondary-alt-f", OpenFindReplace, Some("Launcher"), cx),
        key_binding("secondary-g", FindNext, Some("Launcher"), cx),
        key_binding("secondary-shift-g", FindPrevious, Some("Launcher"), cx),
        // Scoped to the editor pane: escape closes the bar there and
        // falls through to CancelTurn anywhere else.
        key_binding("escape", CloseFind, Some("FileEditorPane"), cx),
        key_binding("escape", CloseFind, Some("FindBar"), cx),
        key_binding(
            "secondary-alt-c",
            ToggleFindCaseSensitive,
            Some("FileEditorPane"),
            cx,
        ),
        key_binding(
            "secondary-alt-w",
            ToggleFindWholeWord,
            Some("FileEditorPane"),
            cx,
        ),
        key_binding(
            "secondary-alt-r",
            ToggleFindRegex,
            Some("FileEditorPane"),
            cx,
        ),
        key_binding("shift-enter", FindPrevious, Some("FindBar"), cx),
        key_binding(
            "secondary-alt-enter",
            ReplaceAllMatches,
            Some("FindBar"),
            cx,
        ),
        // Browser surface. Deeper than "Launcher", so while focus is on the
        // page or its address bar the browser reads the platform's
        // conventional navigation shortcuts; the same keys elsewhere
        // keep their app meanings. The clipboard trio is rebound
        // because GPUI's window view claims key equivalents before
        // AppKit can walk the responder chain into the webview.
        key_binding("secondary-l", FocusBrowserAddress, Some("Browser"), cx),
        key_binding("secondary-r", BrowserReload, Some("Browser"), cx),
        key_binding("secondary-shift-r", BrowserHardReload, Some("Browser"), cx),
        key_binding("secondary-[", BrowserBack, Some("Browser"), cx),
        key_binding("secondary-]", BrowserForward, Some("Browser"), cx),
        key_binding("escape", BrowserStop, Some("Browser"), cx),
        key_binding("secondary-alt-i", BrowserDevtools, Some("Browser"), cx),
        key_binding("secondary-c", WebviewCopy, Some("Browser"), cx),
        key_binding("secondary-x", WebviewCut, Some("Browser"), cx),
        key_binding("secondary-v", WebviewPaste, Some("Browser"), cx),
        key_binding("secondary-a", WebviewSelectAll, Some("Browser"), cx),
        key_binding("escape", BrowserAddressCancel, Some("BrowserAddress"), cx),
        #[cfg(launcher_ghostty)]
        key_binding("secondary-c", TerminalCopy, Some("Terminal"), cx),
        #[cfg(launcher_ghostty)]
        key_binding("secondary-v", TerminalPaste, Some("Terminal"), cx),
        #[cfg(launcher_ghostty)]
        key_binding("secondary-a", TerminalSelectAll, Some("Terminal"), cx),
        key_binding("secondary-k", TerminalClear, Some("Terminal"), cx),
        #[cfg(launcher_ghostty)]
        key_binding("secondary-=", TerminalZoomIn, Some("Terminal"), cx),
        #[cfg(launcher_ghostty)]
        key_binding("secondary-+", TerminalZoomIn, Some("Terminal"), cx),
        #[cfg(launcher_ghostty)]
        key_binding("secondary--", TerminalZoomOut, Some("Terminal"), cx),
        #[cfg(launcher_ghostty)]
        key_binding("secondary-0", TerminalZoomReset, Some("Terminal"), cx),
        key_binding("secondary-t", TerminalNewTab, Some("TerminalPage"), cx),
        key_binding(
            "secondary-shift-w",
            TerminalCloseTab,
            Some("TerminalPage"),
            cx,
        ),
        key_binding("secondary-d", TerminalSplitRight, Some("TerminalPage"), cx),
        key_binding(
            "secondary-shift-d",
            TerminalSplitDown,
            Some("TerminalPage"),
            cx,
        ),
        key_binding(
            "secondary-shift-enter",
            TerminalTogglePaneZoom,
            Some("TerminalPage"),
            cx,
        ),
        key_binding(
            "secondary-alt-left",
            TerminalFocusPaneLeft,
            Some("TerminalPage"),
            cx,
        ),
        key_binding(
            "secondary-alt-right",
            TerminalFocusPaneRight,
            Some("TerminalPage"),
            cx,
        ),
        key_binding(
            "secondary-alt-up",
            TerminalFocusPaneUp,
            Some("TerminalPage"),
            cx,
        ),
        key_binding(
            "secondary-alt-down",
            TerminalFocusPaneDown,
            Some("TerminalPage"),
            cx,
        ),
        key_binding(
            "secondary-alt-[",
            TerminalFocusPrevPane,
            Some("TerminalPage"),
            cx,
        ),
        key_binding(
            "secondary-alt-]",
            TerminalFocusNextPane,
            Some("TerminalPage"),
            cx,
        ),
        key_binding(
            "secondary-ctrl-left",
            TerminalResizePaneLeft,
            Some("TerminalPage"),
            cx,
        ),
        key_binding(
            "secondary-ctrl-right",
            TerminalResizePaneRight,
            Some("TerminalPage"),
            cx,
        ),
        key_binding(
            "secondary-ctrl-up",
            TerminalResizePaneUp,
            Some("TerminalPage"),
            cx,
        ),
        key_binding(
            "secondary-ctrl-down",
            TerminalResizePaneDown,
            Some("TerminalPage"),
            cx,
        ),
        key_binding(
            "secondary-ctrl-=",
            TerminalEqualizeSplits,
            Some("TerminalPage"),
            cx,
        ),
        key_binding(
            "secondary-shift-[",
            TerminalPrevTab,
            Some("TerminalPage"),
            cx,
        ),
        key_binding(
            "secondary-shift-]",
            TerminalNextTab,
            Some("TerminalPage"),
            cx,
        ),
        key_binding("secondary-1", TerminalSelectTab1, Some("TerminalPage"), cx),
        key_binding("secondary-2", TerminalSelectTab2, Some("TerminalPage"), cx),
        key_binding("secondary-3", TerminalSelectTab3, Some("TerminalPage"), cx),
        key_binding("secondary-4", TerminalSelectTab4, Some("TerminalPage"), cx),
        key_binding("secondary-5", TerminalSelectTab5, Some("TerminalPage"), cx),
        key_binding("secondary-6", TerminalSelectTab6, Some("TerminalPage"), cx),
        key_binding("secondary-7", TerminalSelectTab7, Some("TerminalPage"), cx),
        key_binding("secondary-8", TerminalSelectTab8, Some("TerminalPage"), cx),
        key_binding("secondary-9", TerminalSelectTab9, Some("TerminalPage"), cx),
    ]);
}

const DEFAULT_WINDOW_WIDTH: f32 = 1380.0;
const DEFAULT_WINDOW_HEIGHT: f32 = 880.0;
const MIN_WINDOW_WIDTH: f32 = 980.0;
const MIN_WINDOW_HEIGHT: f32 = 680.0;
/// How much titlebar must stay on the display for the window to be dragged
/// back by hand.
const TITLEBAR_GRAB_WIDTH: f32 = 160.0;
const TITLEBAR_GRAB_HEIGHT: f32 = 22.0;
/// Equal inset of the macOS traffic lights from the window's left and top
/// edges, derived from the unified titlebar height so the buttons sit
/// vertically centered inside the titlebar with identical top and left insets.
const TRAFFIC_LIGHT_INSET: f32 = crate::ui::tokens::size::MACOS_TRAFFIC_LIGHT_INSET;

/// Reopen the main window where the user last left it, on the display it was
/// left on. GPUI window bounds are display-relative, so the persisted frame is
/// anchored by resolving the saved display UUID against the connected
/// displays — Zed's scheme — and `display_id` rides along in `WindowOptions`.
/// When that display is gone the same offsets re-anchor on the primary
/// display, and the origin is clamped so the titlebar stays grabbable after
/// any display change.
fn restored_window_placement(cx: &App) -> (WindowBounds, Option<gpui::DisplayId>) {
    let centered = |cx: &App| {
        (
            WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(DEFAULT_WINDOW_WIDTH), px(DEFAULT_WINDOW_HEIGHT)),
                cx,
            )),
            None,
        )
    };
    let Some(saved) = crate::persistence::load_window_state().filter(|saved| {
        [saved.x, saved.y, saved.width, saved.height]
            .iter()
            .all(|value| value.is_finite())
    }) else {
        return centered(cx);
    };
    let display = saved.display.and_then(|uuid| {
        cx.displays()
            .into_iter()
            .find(|display| display.uuid().ok() == Some(uuid))
    });
    let display_id = display.as_ref().map(|display| display.id());
    let Some(anchor) = display.or_else(|| cx.primary_display()) else {
        return centered(cx);
    };
    let anchor_size = anchor.bounds().size;
    let width = saved.width.max(MIN_WINDOW_WIDTH);
    let height = saved.height.max(MIN_WINDOW_HEIGHT);
    let x = saved.x.clamp(
        TITLEBAR_GRAB_WIDTH - width,
        (f32::from(anchor_size.width) - TITLEBAR_GRAB_WIDTH).max(0.0),
    );
    let y = saved.y.clamp(
        0.0,
        (f32::from(anchor_size.height) - TITLEBAR_GRAB_HEIGHT).max(0.0),
    );
    let bounds = Bounds::new(point(px(x), px(y)), size(px(width), px(height)));
    let window_bounds = if saved.maximized {
        WindowBounds::Maximized(bounds)
    } else {
        WindowBounds::Windowed(bounds)
    };
    (window_bounds, display_id)
}

trait LauncherApplicationExt {
    fn with_main_window_reopen(self) -> Self;
}

impl LauncherApplicationExt for Application {
    fn with_main_window_reopen(self) -> Self {
        self.on_reopen(|cx| {
            if let Some(window) = cx.windows().into_iter().next() {
                window
                    .update(cx, |_, window, _| window.activate_window())
                    .ok();
            }
            cx.activate(true);
        });
        self
    }
}

pub fn run() {
    run_with_daemon_token(std::env::var(launcher_client::DAEMON_TOKEN_ENV).ok());
}

pub fn run_with_daemon_token(token: Option<String>) {
    launcher_diagnostics::start("desktop", env!("CARGO_PKG_VERSION"));
    let started = std::time::Instant::now();
    let daemon = crate::daemon::start_process(token).unwrap_or_else(|error| {
        launcher_diagnostics::failed("daemon.start_failed", error.root_cause());
        // Startup is already fatal and there is no event loop to drain on exit.
        launcher_diagnostics::flush();
        panic!("failed to start launcher-daemon: {error:#}")
    });
    let mut event = launcher_diagnostics::Event::new("desktop.supervisor_ready");
    event.source = Some(if daemon.is_remote() {
        "remote"
    } else {
        "local"
    });
    event.elapsed_ms = Some(started.elapsed().as_millis() as u64);
    event.emit();
    gpui_platform::application()
        .with_assets(crate::assets::Assets)
        .with_main_window_reopen()
        .run(move |cx: &mut App| {
            // Linux uses this for Wayland app_id/X11 WM_CLASS and notification
            // attribution. Other platforms also benefit from one stable
            // process identity.
            cx.set_app_identity(APP_ID, APP_NAME);
            crate::assets::register_fonts(cx)
                .inspect_err(|error| {
                    launcher_diagnostics::failed("desktop.fonts_failed", error.root_cause())
                })
                .expect("failed to register bundled fonts");
            gpui_component::init(cx);
            init_key_bindings(cx);
            crate::theme::init(cx);
            crate::platform::init_reduce_motion(cx);

            // Platform updaters only run from a supported release layout (or
            // when explicitly forced for development); everywhere else the
            // menu item is omitted along with the updater itself.
            let updater = crate::updater::Updater::init();
            let updater_available = updater.is_some();
            cx.set_global(crate::updater::UpdaterState(updater));
            cx.on_action(|_: &CheckForUpdates, cx| {
                if let Some(updater) = &cx.global::<crate::updater::UpdaterState>().0 {
                    updater.check_for_updates();
                }
            });
            cx.on_action(|_: &About, _| crate::platform::show_about_panel());

            // Unlike AppKit, Linux has no Dock activation path that can
            // restore a hidden last window. Follow Zed's GPUI precedent and
            // terminate when the final window closes.
            #[cfg(not(target_os = "macos"))]
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();

            let (window_bounds, display_id) = restored_window_placement(cx);
            let launcher_slot = std::rc::Rc::new(std::cell::RefCell::new(None));
            let launcher_out = launcher_slot.clone();
            let open_window = cx.open_window(
                WindowOptions {
                    titlebar: Some(TitlebarOptions {
                        title: Some(APP_NAME.into()),
                        // Windows creates the window without `WS_CAPTION`
                        // either way; asking for the transparent titlebar
                        // is what extends the client area over the frame
                        // so Launcher's own header can host the caption
                        // buttons and drag region.
                        appears_transparent: cfg!(any(target_os = "macos", target_os = "windows")),
                        traffic_light_position: cfg!(target_os = "macos")
                            .then(|| point(px(TRAFFIC_LIGHT_INSET), px(TRAFFIC_LIGHT_INSET))),
                    }),
                    // Launcher moves its custom macOS titlebar explicitly. Keep
                    // the NSWindow movable so native controls and Window-menu
                    // tiling remain enabled.
                    is_movable: true,
                    app_owns_titlebar_drag: cfg!(target_os = "macos"),
                    window_background: if cfg!(target_os = "macos") {
                        WindowBackgroundAppearance::Blurred
                    } else {
                        WindowBackgroundAppearance::Opaque
                    },
                    app_id: Some(APP_ID.to_owned()),
                    // GPUI defaults to compositor/server decorations. If a
                    // Wayland compositor declines them, it reports the
                    // client fallback and Launcher renders that frame itself.
                    #[cfg(target_os = "linux")]
                    icon: crate::platform::linux_app_icon(),
                    window_bounds: Some(window_bounds),
                    display_id,
                    window_min_size: Some(size(px(MIN_WINDOW_WIDTH), px(MIN_WINDOW_HEIGHT))),
                    ..Default::default()
                },
                move |window, cx| {
                    crate::platform::configure_main_window_close_behavior(window, cx);
                    let launcher = Launcher::new(window, cx, daemon);
                    *launcher_slot.borrow_mut() = Some(launcher.clone());
                    #[cfg(not(target_os = "macos"))]
                    {
                        let view = launcher.downgrade();
                        window.on_window_should_close(cx, move |window, cx| {
                            view.update(cx, |launcher, cx| {
                                if launcher.can_close_immediately() {
                                    return true;
                                }
                                launcher.request_quit(window, cx);
                                false
                            })
                            .unwrap_or(true)
                        });
                    }
                    let composer_focus = launcher.read(cx).composer_focus(cx);
                    window.focus(&composer_focus, cx);
                    cx.new(|cx| {
                        use gpui::Styled as _;
                        let root = gpui_component::Root::new(launcher, window, cx);
                        if cfg!(target_os = "macos") {
                            root.bg(gpui::transparent_black())
                        } else {
                            root
                        }
                    })
                },
            );
            cx.spawn(async move |cx| {
                let window = open_window
                    .await
                    .inspect_err(|error| {
                        launcher_diagnostics::failed("desktop.window_failed", error.root_cause())
                    })
                    .expect("failed to open Launcher window");
                cx.update(|cx| {
                    let launcher = launcher_out
                        .borrow_mut()
                        .take()
                        .expect("Launcher entity initialized during open_window");
                    main_window_opened(window, launcher, updater_available, started, cx);
                });
            })
            .detach();
        });
    launcher_diagnostics::finish();
}

fn main_window_opened(
    window: gpui::WindowHandle<gpui_component::Root>,
    launcher: gpui::Entity<Launcher>,
    updater_available: bool,
    started: std::time::Instant,
    cx: &mut App,
) {
    let quit_launcher = launcher.clone();
    cx.on_action(move |_: &Quit, cx| {
        if window
            .update(cx, |_, window, cx| {
                quit_launcher.update(cx, |launcher, cx| launcher.request_quit(window, cx))
            })
            .is_err()
        {
            cx.quit();
        }
    });
    cx.on_system_notification_response({
        let window = window;
        let launcher = launcher.clone();
        move |response, cx| {
            let Some(session_id) = crate::app::task_id_from_notification_tag(&response.tag) else {
                return;
            };
            window
                .update(cx, |_, window, cx| {
                    launcher.update(cx, |launcher, cx| {
                        launcher.open_task_from_notification(session_id, cx);
                    });
                    window.activate_window();
                    cx.activate(true);
                })
                .ok();
            cx.dismiss_system_notification(&response.tag).detach();
        }
    });

    window
        .update(cx, |_, window, cx| {
            crate::platform::configure_sidebar_material(
                window,
                crate::theme::Theme::current(cx).is_dark,
            );
            cx.activate(true);
        })
        .ok();

    set_app_menus(cx, updater_available);
    // A Linux handoff retains the previous prefix until this freshly
    // relaunched build has successfully opened its main window.
    crate::updater::signal_relaunch_ready();
    let mut event = launcher_diagnostics::Event::new("desktop.window_ready");
    event.elapsed_ms = Some(started.elapsed().as_millis() as u64);
    event.emit();
}

/// Rebuild the native menu bar in the active locale. GPUI menus own their
/// labels, so changing language must replace the model as well as redraw the
/// window.
pub(crate) fn set_app_menus(cx: &mut App, updater_available: bool) {
    cx.set_menus(vec![
        Menu {
            name: APP_NAME.into(),
            disabled: false,
            items: {
                let mut items = vec![MenuItem::action(tr!("menu.about", app = APP_NAME), About)];
                if updater_available {
                    items.push(MenuItem::action(
                        tr!("menu.check_for_updates"),
                        CheckForUpdates,
                    ));
                }
                items.push(MenuItem::separator());
                items.extend([
                    MenuItem::action(tr!("menu.settings"), OpenSettings),
                    MenuItem::separator(),
                    MenuItem::action(tr!("menu.quit", app = APP_NAME), Quit),
                ]);
                items
            },
        },
        Menu {
            name: tr!("menu.file").into(),
            disabled: false,
            items: vec![
                MenuItem::action(tr!("menu.new_task"), NewSession),
                MenuItem::action(tr!("menu.new_project"), NewProject),
            ],
        },
        Menu {
            name: tr!("menu.edit").into(),
            disabled: false,
            items: vec![
                MenuItem::action(tr!("menu.undo"), input::Undo),
                MenuItem::action(tr!("menu.redo"), input::Redo),
                MenuItem::separator(),
                MenuItem::action(tr!("menu.cut"), input::Cut),
                MenuItem::action(tr!("menu.copy"), input::Copy),
                MenuItem::action(tr!("menu.paste"), input::Paste),
                MenuItem::action(tr!("menu.select_all"), input::SelectAll),
            ],
        },
        Menu {
            name: tr!("menu.view").into(),
            disabled: false,
            items: vec![
                MenuItem::action(tr!("menu.command_palette"), ToggleCommandPalette),
                MenuItem::separator(),
                MenuItem::action(tr!("menu.toggle_sidebar"), ToggleSidebar),
                MenuItem::action(tr!("menu.toggle_right_panel"), ToggleRightPanel),
                MenuItem::action(tr!("menu.focus_composer"), FocusComposer),
                MenuItem::action(tr!("menu.toggle_model_picker"), ToggleModelPicker),
                MenuItem::action(tr!("menu.toggle_usage_panel"), ToggleUsagePanel),
            ],
        },
        Menu {
            name: tr!("menu.window").into(),
            disabled: false,
            items: vec![
                MenuItem::action(tr!("menu.toggle_fps_counter"), ToggleFpsCounter),
                MenuItem::action(tr!("menu.close_window"), CloseWindow),
            ],
        },
    ]);
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::{Path, PathBuf};

    fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("read src directory") {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                collect_rs_files(&path, out);
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
                out.push(path);
            }
        }
    }

    fn parse_en_placeholders(yaml: &str) -> BTreeMap<String, BTreeSet<String>> {
        let mut map = BTreeMap::new();
        let mut current_key: Option<String> = None;
        for line in yaml.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("_version:") {
                continue;
            }
            if !line.starts_with(' ') && !line.starts_with('\t') {
                if let Some(key) = trimmed.strip_suffix(':') {
                    current_key = Some(key.trim().trim_matches('"').to_owned());
                }
            } else if let Some(rest) = trimmed.strip_prefix("en:")
                && let Some(key) = current_key.clone()
            {
                let mut vars = BTreeSet::new();
                let mut slice = rest;
                while let Some(start) = slice.find("%{") {
                    let after = &slice[start + 2..];
                    let Some(end) = after.find('}') else {
                        break;
                    };
                    vars.insert(after[..end].to_owned());
                    slice = &after[end + 1..];
                }
                map.insert(key, vars);
            }
        }
        map
    }

    fn top_level_named_args(args: &str) -> BTreeSet<String> {
        let mut result = BTreeSet::new();
        let mut depth = 0usize;
        let mut in_string = false;
        let mut escaped = false;
        let bytes = args.as_bytes();
        let mut i = 0;
        let mut segment_start = 0;
        let mut segments = Vec::new();
        while i < bytes.len() {
            let ch = bytes[i] as char;
            if in_string {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_string = false;
                }
            } else {
                match ch {
                    '"' => in_string = true,
                    '(' | '[' | '{' => depth += 1,
                    ')' | ']' | '}' => depth = depth.saturating_sub(1),
                    ',' if depth == 0 => {
                        segments.push(&args[segment_start..i]);
                        segment_start = i + 1;
                    }
                    _ => {}
                }
            }
            i += 1;
        }
        segments.push(&args[segment_start..]);
        for seg in segments {
            if let Some((lhs, _)) = seg.split_once('=') {
                let name = lhs.trim();
                if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    result.insert(name.to_owned());
                }
            }
        }
        result
    }

    #[test]
    fn desktop_tr_calls_resolve_keys_and_pass_all_placeholders() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let app_yml = std::fs::read_to_string(root.join("locales/app.yml")).expect("read app.yml");
        let placeholders = parse_en_placeholders(&app_yml);
        assert!(
            !placeholders.is_empty(),
            "expected entries in locales/app.yml"
        );

        let mut files = Vec::new();
        collect_rs_files(&root.join("src"), &mut files);

        let mut problems = Vec::new();
        for file in files {
            let content = std::fs::read_to_string(&file).expect("read rust source");
            let bytes = content.as_bytes();
            let mut idx = 0;
            while idx < bytes.len() {
                let rem = &bytes[idx..];
                let macro_len = if rem.starts_with(concat!("tr", "!(").as_bytes()) {
                    4
                } else if rem.starts_with(concat!("tr_cow", "!(").as_bytes()) {
                    8
                } else {
                    idx += 1;
                    continue;
                };
                if idx > 0 {
                    let prev = bytes[idx - 1] as char;
                    if prev.is_ascii_alphanumeric() || matches!(prev, '_' | '"' | '\'') {
                        idx += 1;
                        continue;
                    }
                }
                let call_start = idx + macro_len;
                let mut pos = call_start;
                let mut depth = 1usize;
                let mut in_string = false;
                let mut escaped = false;
                while pos < bytes.len() && depth > 0 {
                    let ch = bytes[pos] as char;
                    if in_string {
                        if escaped {
                            escaped = false;
                        } else if ch == '\\' {
                            escaped = true;
                        } else if ch == '"' {
                            in_string = false;
                        }
                    } else {
                        match ch {
                            '"' => in_string = true,
                            '(' => depth += 1,
                            ')' => depth -= 1,
                            _ => {}
                        }
                    }
                    pos += 1;
                }
                let inner = content[call_start..pos.saturating_sub(1)].trim();
                if let Some(after_quote) = inner.strip_prefix('"')
                    && let Some(end_quote) = after_quote.find('"')
                {
                    let key = &after_quote[..end_quote];
                    let rest = after_quote[end_quote + 1..].trim();
                    let rest = rest.strip_prefix(',').unwrap_or(rest);
                    let line = content[..idx].bytes().filter(|&b| b == b'\n').count() + 1;
                    match placeholders.get(key) {
                        None => {
                            problems.push(format!("{}:{line}: unknown key {key:?}", file.display()))
                        }
                        Some(expected) => {
                            let passed = top_level_named_args(rest);
                            if &passed != expected {
                                problems.push(format!(
                                    "{}:{line}: key {key:?} expects placeholders {expected:?}, got {passed:?}",
                                    file.display()
                                ));
                            }
                        }
                    }
                }
                idx = call_start;
            }
        }

        assert!(
            problems.is_empty(),
            "desktop i18n call mismatches:\n{}",
            problems.join("\n")
        );
    }

    #[derive(Default)]
    struct ReservedActions(std::cell::RefCell<Vec<std::any::TypeId>>);

    impl super::ReserveShortcuts for ReservedActions {
        fn reserve<A: gpui::Action>(&self) {
            self.0.borrow_mut().push(std::any::TypeId::of::<A>());
        }
    }

    #[gpui::test]
    fn reserved_shortcuts_are_all_chords(cx: &mut gpui::TestAppContext) {
        let reserved = ReservedActions::default();
        super::reserve_browser_shortcuts(&reserved);
        super::reserve_terminal_shortcuts(&reserved);
        let reserved: BTreeSet<_> = reserved.0.into_inner().into_iter().collect();
        cx.update(|cx| {
            super::init_key_bindings(cx);
            let keymap = cx.key_bindings();
            let mut bound = BTreeSet::new();
            for binding in keymap.borrow().bindings() {
                let action = binding.action().as_any().type_id();
                if !reserved.contains(&action) {
                    continue;
                }
                bound.insert(action);
                for keystroke in binding.keystrokes() {
                    let modifiers = keystroke.inner().modifiers;
                    assert!(
                        modifiers.platform || modifiers.control,
                        "reserving {} would take {:?} from native views",
                        binding.action().name(),
                        keystroke.inner(),
                    );
                }
            }
            // Ghostty's editing and font-size bindings only exist with Ghostty.
            if cfg!(launcher_ghostty) {
                assert_eq!(bound, reserved, "every reserved action has a binding");
            } else {
                assert!(bound.len() > reserved.len() / 2);
            }
        });
    }
}
