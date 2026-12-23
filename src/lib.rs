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
mod theme;
mod ui;
mod updater;

pub use launcher_client::{
    command_env, composer_complete, git_branch, git_commit, i18n, identity, model, model_catalog,
    persistence, projectless, usage, usage_history, worktree,
};

use gpui::{
    App, Application, Bounds, KeyBinding, Menu, MenuItem, TitlebarOptions,
    WindowBackgroundAppearance, WindowBounds, WindowOptions, actions, point, px, size,
};

use crate::app::Launcher;
use crate::identity::{APP_ID, APP_NAME};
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

            cx.bind_keys([
                // `secondary` is Command on macOS and Control elsewhere.
                KeyBinding::new("secondary-q", Quit, None),
                KeyBinding::new("secondary-w", CloseWindow, None),
                KeyBinding::new("secondary-n", NewSession, None),
                KeyBinding::new("secondary-o", NewProject, None),
                KeyBinding::new("secondary-,", OpenSettings, None),
                KeyBinding::new("secondary-b", ToggleSidebar, None),
                KeyBinding::new("secondary-shift-b", ToggleRightPanel, None),
                KeyBinding::new("secondary-k", ToggleCommandPalette, None),
                KeyBinding::new("secondary-alt-shift-f", ToggleFpsCounter, None),
                KeyBinding::new("secondary-[", NavigateBack, Some("Launcher")),
                KeyBinding::new("secondary-]", NavigateForward, Some("Launcher")),
                KeyBinding::new("ctrl-tab", SwitchTaskForward, Some("Launcher")),
                KeyBinding::new("ctrl-shift-tab", SwitchTaskBackward, Some("Launcher")),
                KeyBinding::new("ctrl-escape", CancelTaskSwitch, Some("Launcher")),
                KeyBinding::new("ctrl-shift-escape", CancelTaskSwitch, Some("Launcher")),
                KeyBinding::new("down", SwitchTaskForward, Some("TaskSwitcher")),
                KeyBinding::new("right", SwitchTaskForward, Some("TaskSwitcher")),
                KeyBinding::new("up", SwitchTaskBackward, Some("TaskSwitcher")),
                KeyBinding::new("left", SwitchTaskBackward, Some("TaskSwitcher")),
                KeyBinding::new("home", SelectFirstTask, Some("TaskSwitcher")),
                KeyBinding::new("end", SelectLastTask, Some("TaskSwitcher")),
                KeyBinding::new("enter", ConfirmTaskSwitch, Some("TaskSwitcher")),
                KeyBinding::new("escape", CancelTaskSwitch, Some("TaskSwitcher")),
                KeyBinding::new("secondary-l", FocusComposer, None),
                KeyBinding::new("secondary-/", ToggleModelPicker, None),
                KeyBinding::new("secondary-u", ToggleUsagePanel, None),
                KeyBinding::new("secondary-s", SaveFile, None),
                KeyBinding::new("escape", CancelTurn, Some("Launcher")),
                KeyBinding::new("secondary-c", CopySelection, Some("Launcher")),
                // Find and replace in the right panel's file editor, on the
                // conventional VS Code bindings. The primary shortcut + G cycles matches from
                // the editor without moving focus to the bar.
                KeyBinding::new("secondary-f", OpenFind, Some("Launcher")),
                // The text input's macOS-style Ctrl-F caret binding is more
                // specific than Launcher's root context. Reassert the platform
                // primary shortcut for inputs inside this window so Ctrl-F
                // remains find-in-page on Linux/Windows while Cmd-F keeps the
                // native behavior on macOS.
                KeyBinding::new("secondary-f", OpenFind, Some("Launcher > TextInput")),
                KeyBinding::new("secondary-alt-f", OpenFindReplace, Some("Launcher")),
                KeyBinding::new("secondary-g", FindNext, Some("Launcher")),
                KeyBinding::new("secondary-shift-g", FindPrevious, Some("Launcher")),
                // Scoped to the editor pane: escape closes the bar there and
                // falls through to CancelTurn anywhere else.
                KeyBinding::new("escape", CloseFind, Some("FileEditorPane")),
                KeyBinding::new("escape", CloseFind, Some("FindBar")),
                KeyBinding::new(
                    "secondary-alt-c",
                    ToggleFindCaseSensitive,
                    Some("FileEditorPane"),
                ),
                KeyBinding::new(
                    "secondary-alt-w",
                    ToggleFindWholeWord,
                    Some("FileEditorPane"),
                ),
                KeyBinding::new("secondary-alt-r", ToggleFindRegex, Some("FileEditorPane")),
                KeyBinding::new("shift-enter", FindPrevious, Some("FindBar")),
                KeyBinding::new("secondary-alt-enter", ReplaceAllMatches, Some("FindBar")),
                // Browser surface. Deeper than "Launcher", so while focus is on the
                // page or its address bar the browser reads the platform's
                // conventional navigation shortcuts; the same keys elsewhere
                // keep their app meanings. The clipboard trio is rebound
                // because GPUI's window view claims key equivalents before
                // AppKit can walk the responder chain into the webview.
                KeyBinding::new("secondary-l", FocusBrowserAddress, Some("Browser")),
                KeyBinding::new("secondary-r", BrowserReload, Some("Browser")),
                KeyBinding::new("secondary-shift-r", BrowserHardReload, Some("Browser")),
                KeyBinding::new("secondary-[", BrowserBack, Some("Browser")),
                KeyBinding::new("secondary-]", BrowserForward, Some("Browser")),
                KeyBinding::new("escape", BrowserStop, Some("Browser")),
                KeyBinding::new("secondary-alt-i", BrowserDevtools, Some("Browser")),
                KeyBinding::new("secondary-c", WebviewCopy, Some("Browser")),
                KeyBinding::new("secondary-x", WebviewCut, Some("Browser")),
                KeyBinding::new("secondary-v", WebviewPaste, Some("Browser")),
                KeyBinding::new("secondary-a", WebviewSelectAll, Some("Browser")),
                KeyBinding::new("escape", BrowserAddressCancel, Some("BrowserAddress")),
                #[cfg(launcher_ghostty)]
                KeyBinding::new("secondary-c", TerminalCopy, Some("Terminal")),
                #[cfg(launcher_ghostty)]
                KeyBinding::new("secondary-v", TerminalPaste, Some("Terminal")),
                #[cfg(launcher_ghostty)]
                KeyBinding::new("secondary-a", TerminalSelectAll, Some("Terminal")),
                KeyBinding::new("secondary-k", TerminalClear, Some("Terminal")),
                #[cfg(launcher_ghostty)]
                KeyBinding::new("secondary-=", TerminalZoomIn, Some("Terminal")),
                #[cfg(launcher_ghostty)]
                KeyBinding::new("secondary-+", TerminalZoomIn, Some("Terminal")),
                #[cfg(launcher_ghostty)]
                KeyBinding::new("secondary--", TerminalZoomOut, Some("Terminal")),
                #[cfg(launcher_ghostty)]
                KeyBinding::new("secondary-0", TerminalZoomReset, Some("Terminal")),
                KeyBinding::new("secondary-t", TerminalNewTab, Some("TerminalPage")),
                KeyBinding::new("secondary-shift-w", TerminalCloseTab, Some("TerminalPage")),
                KeyBinding::new("secondary-d", TerminalSplitRight, Some("TerminalPage")),
                KeyBinding::new("secondary-shift-d", TerminalSplitDown, Some("TerminalPage")),
                KeyBinding::new(
                    "secondary-shift-enter",
                    TerminalTogglePaneZoom,
                    Some("TerminalPage"),
                ),
                KeyBinding::new(
                    "secondary-alt-left",
                    TerminalFocusPaneLeft,
                    Some("TerminalPage"),
                ),
                KeyBinding::new(
                    "secondary-alt-right",
                    TerminalFocusPaneRight,
                    Some("TerminalPage"),
                ),
                KeyBinding::new(
                    "secondary-alt-up",
                    TerminalFocusPaneUp,
                    Some("TerminalPage"),
                ),
                KeyBinding::new(
                    "secondary-alt-down",
                    TerminalFocusPaneDown,
                    Some("TerminalPage"),
                ),
                KeyBinding::new(
                    "secondary-alt-[",
                    TerminalFocusPrevPane,
                    Some("TerminalPage"),
                ),
                KeyBinding::new(
                    "secondary-alt-]",
                    TerminalFocusNextPane,
                    Some("TerminalPage"),
                ),
                KeyBinding::new(
                    "secondary-ctrl-left",
                    TerminalResizePaneLeft,
                    Some("TerminalPage"),
                ),
                KeyBinding::new(
                    "secondary-ctrl-right",
                    TerminalResizePaneRight,
                    Some("TerminalPage"),
                ),
                KeyBinding::new(
                    "secondary-ctrl-up",
                    TerminalResizePaneUp,
                    Some("TerminalPage"),
                ),
                KeyBinding::new(
                    "secondary-ctrl-down",
                    TerminalResizePaneDown,
                    Some("TerminalPage"),
                ),
                KeyBinding::new(
                    "secondary-ctrl-=",
                    TerminalEqualizeSplits,
                    Some("TerminalPage"),
                ),
                KeyBinding::new("secondary-shift-[", TerminalPrevTab, Some("TerminalPage")),
                KeyBinding::new("secondary-shift-]", TerminalNextTab, Some("TerminalPage")),
                KeyBinding::new("secondary-1", TerminalSelectTab1, Some("TerminalPage")),
                KeyBinding::new("secondary-2", TerminalSelectTab2, Some("TerminalPage")),
                KeyBinding::new("secondary-3", TerminalSelectTab3, Some("TerminalPage")),
                KeyBinding::new("secondary-4", TerminalSelectTab4, Some("TerminalPage")),
                KeyBinding::new("secondary-5", TerminalSelectTab5, Some("TerminalPage")),
                KeyBinding::new("secondary-6", TerminalSelectTab6, Some("TerminalPage")),
                KeyBinding::new("secondary-7", TerminalSelectTab7, Some("TerminalPage")),
                KeyBinding::new("secondary-8", TerminalSelectTab8, Some("TerminalPage")),
                KeyBinding::new("secondary-9", TerminalSelectTab9, Some("TerminalPage")),
            ]);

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
            let window = cx
                .open_window(
                    WindowOptions {
                        titlebar: Some(TitlebarOptions {
                            title: Some(APP_NAME.into()),
                            // Windows creates the window without `WS_CAPTION`
                            // either way; asking for the transparent titlebar
                            // is what extends the client area over the frame
                            // so Launcher's own header can host the caption
                            // buttons and drag region.
                            appears_transparent: cfg!(any(
                                target_os = "macos",
                                target_os = "windows"
                            )),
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
                        launcher
                    },
                )
                .inspect_err(|error| {
                    launcher_diagnostics::failed("desktop.window_failed", error.root_cause())
                })
                .expect("failed to open Launcher window");

            cx.on_action(move |_: &Quit, cx| {
                if window
                    .update(cx, |launcher, window, cx| launcher.request_quit(window, cx))
                    .is_err()
                {
                    cx.quit();
                }
            });
            cx.on_system_notification_response({
                let window = window;
                move |response, cx| {
                    let Some(session_id) = crate::app::task_id_from_notification_tag(&response.tag)
                    else {
                        return;
                    };
                    window
                        .update(cx, |launcher, window, cx| {
                            launcher.open_task_from_notification(session_id, cx);
                            window.activate_window();
                            cx.activate(true);
                        })
                        .ok();
                    cx.dismiss_system_notification(&response.tag);
                }
            });

            window
                .update(cx, |_, window, cx| {
                    crate::platform::sync_scene_overlay_cursor_rects(window);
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
        });
    launcher_diagnostics::finish();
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
