use gpui::Window;

#[cfg(target_os = "macos")]
pub fn show_about_panel() {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSApplication;

    let Some(main_thread) = MainThreadMarker::new() else {
        return;
    };
    NSApplication::sharedApplication(main_thread).orderFrontStandardAboutPanel(None);
}

#[cfg(not(target_os = "macos"))]
pub fn show_about_panel() {}

/// Register embedded font data with CoreText at process scope. GPUI's
/// `add_fonts` only feeds its private font-kit source, which CoreText cascade
/// matching cannot see — and it refuses symbols-only faces outright (fonts
/// with no 'm' glyph). Fonts referenced through `FontFallbacks` therefore
/// must be registered here instead.
#[cfg(target_os = "macos")]
pub fn register_fonts_with_coretext(fonts: &[&'static [u8]]) -> anyhow::Result<()> {
    use std::ffi::c_void;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGDataProviderCreateWithData(
            info: *mut c_void,
            data: *const u8,
            size: usize,
            release_callback: *const c_void,
        ) -> *mut c_void;
        fn CGFontCreateWithDataProvider(provider: *mut c_void) -> *mut c_void;
        fn CGDataProviderRelease(provider: *mut c_void);
        fn CGFontRelease(font: *mut c_void);
    }
    #[link(name = "CoreText", kind = "framework")]
    unsafe extern "C" {
        fn CTFontManagerRegisterGraphicsFont(font: *mut c_void, error: *mut *mut c_void) -> bool;
    }

    for (index, data) in fonts.iter().enumerate() {
        unsafe {
            let provider = CGDataProviderCreateWithData(
                std::ptr::null_mut(),
                data.as_ptr(),
                data.len(),
                std::ptr::null(),
            );
            anyhow::ensure!(!provider.is_null(), "font {index}: not a readable buffer");
            let font = CGFontCreateWithDataProvider(provider);
            CGDataProviderRelease(provider);
            anyhow::ensure!(!font.is_null(), "font {index}: not a valid font");
            let registered = CTFontManagerRegisterGraphicsFont(font, std::ptr::null_mut());
            CGFontRelease(font);
            anyhow::ensure!(registered, "font {index}: CoreText registration failed");
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub fn register_fonts_with_coretext(_: &[&'static [u8]]) -> anyhow::Result<()> {
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn init_reduce_motion(cx: &mut gpui::App) {
    use objc2_app_kit::NSWorkspace;

    cx.set_reduce_motion(NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion());
}

#[cfg(target_os = "linux")]
pub fn init_reduce_motion(cx: &mut gpui::App) {
    if let Ok(value) = std::env::var("LAUNCHER_REDUCE_MOTION")
        && let Some(enabled) = parse_boolean_setting(&value)
    {
        cx.set_reduce_motion(enabled);
        return;
    }

    // GNOME exposes its animation preference through GSettings. Resolve it
    // once off the UI thread; frames only read GPUI's in-memory flag.
    cx.spawn(async move |cx| {
        let enabled = cx
            .background_executor()
            .spawn(async move { linux_reduce_motion_enabled() })
            .await;
        cx.update(|cx| cx.set_reduce_motion(enabled));
    })
    .detach();
}

#[cfg(target_os = "linux")]
fn linux_reduce_motion_enabled() -> bool {
    std::process::Command::new("gsettings")
        .args(["get", "org.gnome.desktop.interface", "enable-animations"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .and_then(|value| parse_boolean_setting(&value))
        .is_some_and(|animations_enabled| !animations_enabled)
}

/// Ease of Access → "Show animations in Windows" clears
/// `SPI_GETCLIENTAREAANIMATION`. GPUI has no Windows implementation of its
/// own, and the call only reads a cached user setting, so startup can ask
/// directly.
#[cfg(target_os = "windows")]
pub fn init_reduce_motion(cx: &mut gpui::App) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW,
    };

    let mut animations_enabled: i32 = 1;
    let read = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            std::ptr::from_mut(&mut animations_enabled).cast(),
            0,
        )
    };
    if read != 0 {
        cx.set_reduce_motion(animations_enabled == 0);
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
pub fn init_reduce_motion(_: &mut gpui::App) {}

#[cfg(target_os = "linux")]
fn parse_boolean_setting(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Deliver an audible macOS notification. GPUI owns the notification-center
/// delegate (and therefore click responses); Launcher only supplies content here
/// because GPUI's generic payload does not currently expose a sound field.
#[cfg(target_os = "macos")]
pub fn show_task_notification(tag: &str, title: &str, body: &str, _: &gpui::App) {
    use block2::RcBlock;
    use objc2::runtime::Bool;
    use objc2_foundation::{NSBundle, NSError, NSString};
    use objc2_user_notifications::{
        UNAuthorizationOptions, UNMutableNotificationContent, UNNotificationRequest,
        UNNotificationSound, UNUserNotificationCenter,
    };

    // UserNotifications raises an Objective-C exception for an executable
    // outside an application bundle, including unit tests and `cargo run`.
    if NSBundle::mainBundle().bundleIdentifier().is_none() {
        return;
    }

    let tag = tag.to_owned();
    let title = title.to_owned();
    let body = body.to_owned();
    let authorization = RcBlock::new(move |granted: Bool, _error: *mut NSError| {
        if !granted.as_bool() {
            return;
        }

        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str(&title));
        content.setBody(&NSString::from_str(&body));
        content.setSound(Some(&UNNotificationSound::defaultSound()));

        // A nil trigger delivers immediately. The stable task tag replaces an
        // older completion banner for the same task and comes back on click.
        let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
            &NSString::from_str(&tag),
            &content,
            None,
        );
        UNUserNotificationCenter::currentNotificationCenter()
            .addNotificationRequest_withCompletionHandler(&request, None);
    });
    UNUserNotificationCenter::currentNotificationCenter()
        .requestAuthorizationWithOptions_completionHandler(
            UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound,
            &authorization,
        );
}

#[cfg(not(target_os = "macos"))]
pub fn show_task_notification(tag: &str, title: &str, body: &str, cx: &gpui::App) {
    cx.show_system_notification(gpui::SystemNotification {
        tag: tag.to_owned().into(),
        title: title.to_owned().into(),
        body: body.to_owned().into(),
        actions: Vec::new(),
    });
}

#[cfg(target_os = "macos")]
fn app_icon_for_application_path(
    application_path: &objc2_foundation::NSString,
) -> Option<std::sync::Arc<gpui::Image>> {
    use objc2::AnyThread;
    use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep, NSWorkspace};
    use objc2_foundation::{NSDictionary, NSPoint, NSRect, NSSize};

    let image = NSWorkspace::sharedWorkspace().iconForFile(application_path);
    image.setSize(NSSize::new(32.0, 32.0));
    // Extract one small representation. `TIFFRepresentation` would serialize
    // the icon's entire rep stack — ~72 MB and hundreds of milliseconds per
    // app for a 1024px icon — and then hand GPUI a 1024px PNG to decode on
    // first paint. Proposing a 32pt rect selects the nearest small rep.
    let mut proposed = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(32.0, 32.0));
    let cg_image =
        unsafe { image.CGImageForProposedRect_context_hints(&mut proposed, None, None) }?;
    let bitmap_rep = NSBitmapImageRep::initWithCGImage(NSBitmapImageRep::alloc(), &cg_image);
    let properties = NSDictionary::new();
    let png_data = unsafe {
        bitmap_rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &properties)
    }?;
    let bytes = unsafe { png_data.as_bytes_unchecked() };
    (!bytes.is_empty()).then(|| {
        std::sync::Arc::new(gpui::Image::from_bytes(
            gpui::ImageFormat::Png,
            bytes.to_vec(),
        ))
    })
}

#[cfg(target_os = "macos")]
pub fn load_app_icon_for_bundle_id(bundle_id: &str) -> Option<std::sync::Arc<gpui::Image>> {
    use objc2_app_kit::NSWorkspace;
    use objc2_foundation::NSString;

    let bundle_id = NSString::from_str(bundle_id);
    let application_url =
        NSWorkspace::sharedWorkspace().URLForApplicationWithBundleIdentifier(&bundle_id)?;
    let application_path = application_url.path()?;
    app_icon_for_application_path(&application_path)
}

#[cfg(not(target_os = "macos"))]
pub fn load_app_icon_for_bundle_id(_: &str) -> Option<std::sync::Arc<gpui::Image>> {
    None
}

/// A folder-capable application the header's "open project in" control can
/// target, resolved against what is installed on this machine.
#[derive(Clone)]
pub struct ExternalApp {
    /// Stable identifier persisted as the user's preferred target.
    pub id: &'static str,
    pub label: &'static str,
    /// The bundle id that resolved here, for launching.
    pub bundle_id: &'static str,
    pub icon: std::sync::Arc<gpui::Image>,
}

/// Known folder-capable apps in menu order — editors, the file manager,
/// terminals, IDEs. An entry lists every bundle id it ships under; the first
/// installed one wins.
#[cfg(target_os = "macos")]
const TERMY_BUNDLE_ID: &str = "com.lassevestergaard.termy";

#[cfg(target_os = "macos")]
const OPEN_IN_CATALOG: &[(&str, &str, &[&str])] = &[
    ("vscode", "VS Code", &["com.microsoft.VSCode"]),
    ("cursor", "Cursor", &["com.todesktop.230313mzl4w4u92"]),
    ("zed", "Zed", &["dev.zed.Zed", "dev.zed.Zed-Preview"]),
    ("finder", "Finder", &["com.apple.finder"]),
    ("terminal", "Terminal", &["com.apple.Terminal"]),
    ("termy", "Termy", &[TERMY_BUNDLE_ID]),
    ("iterm2", "iTerm2", &["com.googlecode.iterm2"]),
    ("kitty", "Kitty", &["net.kovidgoyal.kitty"]),
    ("ghostty", "Ghostty", &["com.mitchellh.ghostty"]),
    ("warp", "Warp", &["dev.warp.Warp-Stable", "dev.warp.Warp"]),
    ("xcode", "Xcode", &["com.apple.dt.Xcode"]),
    (
        "android-studio",
        "Android Studio",
        &["com.google.android.studio"],
    ),
];

/// Resolve which catalog apps are installed, with their icons.
#[cfg(target_os = "macos")]
pub fn detect_open_in_apps() -> Vec<ExternalApp> {
    use objc2_app_kit::NSWorkspace;
    use objc2_foundation::NSString;

    let workspace = NSWorkspace::sharedWorkspace();
    OPEN_IN_CATALOG
        .iter()
        .filter_map(|&(id, label, bundle_ids)| {
            bundle_ids.iter().find_map(|&bundle_id| {
                let application_url = workspace
                    .URLForApplicationWithBundleIdentifier(&NSString::from_str(bundle_id))?;
                let application_path = application_url.path()?;
                Some(ExternalApp {
                    id,
                    label,
                    bundle_id,
                    icon: app_icon_for_application_path(&application_path)?,
                })
            })
        })
        .collect()
}

#[cfg(not(target_os = "macos"))]
pub fn detect_open_in_apps() -> Vec<ExternalApp> {
    Vec::new()
}

/// Open `path` in the application `bundle_id`, activating it. Launch Services
/// delivers the open asynchronously, so this never blocks.
#[cfg(target_os = "macos")]
pub fn open_path_in_app(path: &std::path::Path, bundle_id: &str) {
    use objc2_app_kit::{NSWorkspace, NSWorkspaceOpenConfiguration};
    use objc2_foundation::{NSArray, NSString, NSURL};

    let workspace = NSWorkspace::sharedWorkspace();
    let Some(application_url) =
        workspace.URLForApplicationWithBundleIdentifier(&NSString::from_str(bundle_id))
    else {
        return;
    };
    let url = if bundle_id == TERMY_BUNDLE_ID {
        // Termy rejects folder file URLs; its public new-tab route accepts the
        // working directory as an encoded query parameter instead.
        let Some(url) = NSURL::URLWithString(&NSString::from_str(&termy_open_url(path))) else {
            return;
        };
        url
    } else {
        NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()))
    };
    workspace.openURLs_withApplicationAtURL_configuration_completionHandler(
        &NSArray::from_retained_slice(&[url]),
        &application_url,
        &NSWorkspaceOpenConfiguration::configuration(),
        None,
    );
}

#[cfg(target_os = "macos")]
fn termy_open_url(path: &std::path::Path) -> String {
    let mut url = url::Url::parse("termy://new").expect("static Termy URL should be valid");
    url.query_pairs_mut()
        .append_pair("dir", &path.to_string_lossy());
    url.into()
}

#[cfg(not(target_os = "macos"))]
pub fn open_path_in_app(_: &std::path::Path, _: &str) {}

/// Select `path` in the platform file manager. GPUI dispatches Linux portal
/// and subprocess work away from the UI thread.
pub fn reveal_in_file_manager(path: &std::path::Path, cx: &gpui::App) {
    cx.reveal_path(path);
}

/// Decode the embedded desktop icon once. X11 consumes the RGBA pixels from
/// `WindowOptions`; Wayland associates the window through `app_id` and its
/// installed desktop entry.
#[cfg(target_os = "linux")]
pub fn linux_app_icon() -> Option<std::sync::Arc<image::RgbaImage>> {
    static ICON: std::sync::LazyLock<Option<std::sync::Arc<image::RgbaImage>>> =
        std::sync::LazyLock::new(|| {
            image::load_from_memory(include_bytes!("../resources/app-icon.png"))
                .ok()
                .map(|image| std::sync::Arc::new(image.into_rgba8()))
        });
    ICON.clone()
}

/// A compact shortcut label for the platform's primary GUI modifier.
pub const fn primary_shortcut<'a>(macos: &'a str, other: &'a str) -> &'a str {
    if cfg!(target_os = "macos") {
        macos
    } else {
        other
    }
}

/// Keep Launcher's single main window alive when the user closes it. This preserves
/// the current session and lets a Dock activation reveal the same GPUI window.
#[cfg(target_os = "macos")]
pub fn configure_main_window_close_behavior(window: &Window, cx: &gpui::App) {
    window.on_window_should_close(cx, |window, _| {
        hide_window(window);
        false
    });
}

#[cfg(not(target_os = "macos"))]
pub fn configure_main_window_close_behavior(_: &Window, _: &gpui::App) {}

#[cfg(target_os = "macos")]
pub fn hide_window(window: &mut Window) {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSView;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return;
    };
    let Some(_main_thread) = MainThreadMarker::new() else {
        return;
    };

    // GPUI owns this view and its NSWindow. AppKit access stays on the main
    // thread, and orderOut hides without triggering GPUI's close callback.
    unsafe {
        let view = handle.ns_view.cast::<NSView>().as_ref();
        if let Some(native_window) = view.window() {
            native_window.orderOut(None);
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub fn hide_window(window: &mut Window) {
    window.remove_window();
}

#[cfg(target_os = "macos")]
thread_local! {
    static SHELL_TINT_VIEW: std::cell::RefCell<Option<objc2::rc::Retained<objc2_app_kit::NSView>>> =
        const { std::cell::RefCell::new(None) };
}

pub fn start_window_move(window: &Window) {
    window.start_window_move();
}

/// Perform the platform's titlebar double-click action. GPUI delegates this
/// to the user's system preference on macOS, while Linux client decorations
/// must toggle maximize explicitly.
pub fn titlebar_double_click(window: &Window) {
    #[cfg(target_os = "macos")]
    window.titlebar_double_click();

    // Windows performs the user's configured caption double-click action in
    // `DefWindowProc`, which sees the click because the drag region reports
    // itself as caption to the hit test.
    #[cfg(target_os = "windows")]
    let _ = window;

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    if window.window_controls().maximize && window.is_resizable() {
        window.zoom_window();
    }
}

/// GPUI clears backgrounds inside its blur view on each layer update. Keep
/// the shell tint in a sibling between that view and GPUI's Metal content.
#[cfg(target_os = "macos")]
pub fn configure_sidebar_material(window: &Window, dark: bool) {
    use objc2::{MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{
        NSAutoresizingMaskOptions, NSColor, NSView, NSVisualEffectBlendingMode,
        NSVisualEffectMaterial, NSVisualEffectState, NSVisualEffectView, NSWindowOrderingMode,
    };
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return;
    };
    let Some(main_thread) = MainThreadMarker::new() else {
        return;
    };

    // GPUI owns the view hierarchy and creates the effect view before the
    // root entity is installed. We only adjust public AppKit properties.
    unsafe {
        let view = handle.ns_view.cast::<NSView>().as_ref();
        let Some(native_window) = view.window() else {
            return;
        };
        let background = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.0, 0.0, 0.0, 0.25)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.0)
        };
        native_window.setBackgroundColor(Some(&background));

        let Some(content_view) = native_window.contentView() else {
            return;
        };

        let mut configured_effect = false;
        for subview in content_view.subviews().iter() {
            let Some(effect_view) = subview.downcast_ref::<NSVisualEffectView>() else {
                continue;
            };
            effect_view.setMaterial(NSVisualEffectMaterial::Sidebar);
            effect_view.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
            effect_view.setState(NSVisualEffectState::Active);
            configured_effect = true;
        }
        if !configured_effect {
            return;
        }

        // Leave about a fifth of the blurred backdrop visible. White needs
        // slightly more coverage to keep dark windows from graying the shell.
        let tint = if dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.07, 0.07, 0.07, 0.80)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.82)
        };

        SHELL_TINT_VIEW.with_borrow_mut(|slot| {
            let needs_new_view = slot.as_ref().is_none_or(|tint_view| {
                tint_view
                    .window()
                    .as_deref()
                    .is_none_or(|window| !std::ptr::eq(window, native_window.as_ref()))
            });
            if needs_new_view {
                // Span the full window behind GPUI's Metal view so the sidebar,
                // transparent main/right-panel titlebars, and floating canvas
                // gutters all reveal one seamless macOS frosted glass shell.
                let frame = content_view.bounds();
                let tint_view = NSView::initWithFrame(NSView::alloc(main_thread), frame);
                tint_view.setAutoresizingMask(
                    NSAutoresizingMaskOptions::ViewWidthSizable
                        | NSAutoresizingMaskOptions::ViewHeightSizable,
                );
                // Assign the layer first so AppKit hosts our tint layer.
                tint_view.setLayer(Some(&objc2_quartz_core::CALayer::layer()));
                tint_view.setWantsLayer(true);
                content_view.addSubview_positioned_relativeTo(
                    &tint_view,
                    NSWindowOrderingMode::Below,
                    Some(view),
                );
                *slot = Some(tint_view);
            }

            if let Some(layer) = slot.as_ref().and_then(|tint_view| tint_view.layer()) {
                layer.setBackgroundColor(Some(&tint.CGColor()));
            }
        });
    }
}

#[cfg(not(target_os = "macos"))]
pub fn configure_sidebar_material(_: &Window, _: bool) {}

/// Follow macOS when `dark` is `None`, otherwise force the native titlebar,
/// traffic lights, menus, and vibrancy to the selected appearance.
#[cfg(target_os = "macos")]
pub fn set_window_appearance(window: &Window, dark: Option<bool>) {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{
        NSAppearance, NSAppearanceCustomization, NSAppearanceNameAqua, NSAppearanceNameDarkAqua,
        NSView,
    };
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return;
    };
    let Some(_main_thread) = MainThreadMarker::new() else {
        return;
    };

    unsafe {
        let view = handle.ns_view.cast::<NSView>().as_ref();
        let Some(native_window) = view.window() else {
            return;
        };
        let appearance = dark.and_then(|dark| {
            NSAppearance::appearanceNamed(if dark {
                NSAppearanceNameDarkAqua
            } else {
                NSAppearanceNameAqua
            })
        });
        native_window.setAppearance(appearance.as_deref());
    }
}

#[cfg(not(target_os = "macos"))]
pub fn set_window_appearance(_: &Window, _: Option<bool>) {}

/// GPUI's pinned macOS backend invalidates cursor rects only on style changes.
/// AppKit can ask for the same cursor again without a new GPUI hit test. Cover
/// both the ordinary window and the optional scene overlay above WKWebView.
#[cfg(target_os = "macos")]
pub fn install_scene_overlay_cursor_fix() {
    macos_overlay_cursor::install();
}

#[cfg(not(target_os = "macos"))]
pub fn install_scene_overlay_cursor_fix() {}

/// Run once on window creation and again when the optional overlay is attached.
#[cfg(target_os = "macos")]
pub fn sync_scene_overlay_cursor_rects(window: &Window) {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSView;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    install_scene_overlay_cursor_fix();

    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return;
    };
    let Some(_main_thread) = MainThreadMarker::new() else {
        return;
    };

    unsafe {
        let view = handle.ns_view.cast::<NSView>().as_ref();
        if let Some(native_window) = view.window() {
            macos_overlay_cursor::track_cursor_updates(view);
            native_window.invalidateCursorRectsForView(view);
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub fn sync_scene_overlay_cursor_rects(_: &Window) {}

/// Invalidate any sibling `GPUIOverlayView`'s cursor rects when a native child
/// view (such as `WKWebView`) changes bounds or visibility, so the pass-through
/// cutout around the webview stays in sync.
#[cfg(target_os = "macos")]
pub fn invalidate_scene_overlay_cursor_rects_for_sibling(sibling: &objc2_app_kit::NSView) {
    let Some(superview) = (unsafe { sibling.superview() }) else {
        return;
    };
    let Some(native_window) = superview.window() else {
        return;
    };
    for view in superview.subviews().iter() {
        if view.class().name() == c"GPUIOverlayView" {
            native_window.invalidateCursorRectsForView(&view);
        }
    }
}

#[cfg(target_os = "macos")]
mod macos_overlay_cursor {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::sync::{Once, OnceLock};

    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
    use objc2::{AnyThread, ClassType, ffi, msg_send, sel};
    use objc2_app_kit::{
        NSCursor, NSEvent, NSTrackingArea, NSTrackingAreaOptions, NSView, NSWindow,
    };
    use objc2_foundation::{NSPoint, NSRect, NSSize};

    type AddCursorRectFn = unsafe extern "C-unwind" fn(&NSView, Sel, NSRect, *mut AnyObject);
    type CursorUpdateFn = unsafe extern "C-unwind" fn(&NSView, Sel, &NSEvent);
    type HitTestFn = unsafe extern "C-unwind" fn(&NSView, Sel, NSPoint) -> *mut NSView;
    type InvalidateCursorRectsFn = unsafe extern "C-unwind" fn(&NSWindow, Sel, *mut NSView);

    static CURSOR_KEY: u8 = 0;
    static VIEW_UPDATES_INSTALLED: OnceLock<bool> = OnceLock::new();
    static INSTALL: Once = Once::new();
    static ORIG_ADD_CURSOR_RECT: OnceLock<AddCursorRectFn> = OnceLock::new();
    static ORIG_OVERLAY_HIT_TEST: OnceLock<HitTestFn> = OnceLock::new();
    static ORIG_INVALIDATE_CURSOR_RECTS: OnceLock<InvalidateCursorRectsFn> = OnceLock::new();

    thread_local! {
        static OVERLAY_ACTIVE_STATE: RefCell<HashMap<usize, bool>> = RefCell::new(HashMap::new());
    }

    pub(super) fn install() {
        INSTALL.call_once(|| unsafe {
            let Some(gpui_view_cls) = AnyClass::get(c"GPUIView") else {
                return;
            };
            // Install independently of the webview fork's optional overlay.
            VIEW_UPDATES_INSTALLED.get_or_init(|| install_view_cursor_updates(gpui_view_cls));

            let Some(overlay_cls) = AnyClass::get(c"GPUIOverlayView") else {
                return;
            };

            let reset_sel = sel!(resetCursorRects);
            let gpui_reset_method =
                ffi::class_getInstanceMethod(gpui_view_cls as *const AnyClass, reset_sel);
            if gpui_reset_method.is_null() {
                return;
            }
            let Some(gpui_reset_imp) = ffi::method_getImplementation(gpui_reset_method) else {
                return;
            };
            let gpui_reset_types = ffi::method_getTypeEncoding(gpui_reset_method);

            // `class_addMethod` returns false if `GPUIOverlayView` already
            // defines its own `resetCursorRects` (e.g. in a future GPUI
            // upgrade), in which case we leave upstream behavior untouched.
            let added_reset = ffi::class_addMethod(
                overlay_cls as *const AnyClass as *mut AnyClass,
                reset_sel,
                gpui_reset_imp,
                gpui_reset_types,
            );
            if !added_reset.as_bool() {
                return;
            }

            let add_cursor_sel = sel!(addCursorRect:cursor:);
            let nsview_add_method =
                ffi::class_getInstanceMethod(NSView::class() as *const AnyClass, add_cursor_sel);
            let hit_test_sel = sel!(hitTest:);
            let overlay_hit_method =
                ffi::class_getInstanceMethod(overlay_cls as *const AnyClass, hit_test_sel);

            if !nsview_add_method.is_null()
                && !overlay_hit_method.is_null()
                && let Some(orig_add_imp) = ffi::method_getImplementation(nsview_add_method)
                && let Some(orig_hit_imp) = ffi::method_getImplementation(overlay_hit_method)
            {
                let orig_add: AddCursorRectFn = std::mem::transmute(orig_add_imp);
                let _ = ORIG_ADD_CURSOR_RECT.set(orig_add);

                let orig_hit: HitTestFn = std::mem::transmute(orig_hit_imp);
                let _ = ORIG_OVERLAY_HIT_TEST.set(orig_hit);

                let add_types = ffi::method_getTypeEncoding(nsview_add_method);
                let add_imp: Imp = std::mem::transmute(overlay_add_cursor_rect as AddCursorRectFn);
                let _ = ffi::class_addMethod(
                    overlay_cls as *const AnyClass as *mut AnyClass,
                    add_cursor_sel,
                    add_imp,
                    add_types,
                );

                let hit_imp: Imp = std::mem::transmute(overlay_hit_test as HitTestFn);
                let _ = ffi::method_setImplementation(overlay_hit_method, hit_imp);
            }

            let invalidate_sel = sel!(invalidateCursorRectsForView:);
            let nswindow_invalidate_method =
                ffi::class_getInstanceMethod(NSWindow::class() as *const AnyClass, invalidate_sel);
            if !nswindow_invalidate_method.is_null()
                && let Some(orig_invalidate_imp) =
                    ffi::method_getImplementation(nswindow_invalidate_method)
            {
                let orig_invalidate: InvalidateCursorRectsFn =
                    std::mem::transmute(orig_invalidate_imp);
                let _ = ORIG_INVALIDATE_CURSOR_RECTS.set(orig_invalidate);
                let invalidate_types = ffi::method_getTypeEncoding(nswindow_invalidate_method);
                let invalidate_imp: Imp = std::mem::transmute(
                    window_invalidate_cursor_rects_for_view as InvalidateCursorRectsFn,
                );

                for class_name in [c"GPUIWindow", c"GPUIPanel"] {
                    if let Some(window_cls) = AnyClass::get(class_name) {
                        let _ = ffi::class_addMethod(
                            window_cls as *const AnyClass as *mut AnyClass,
                            invalidate_sel,
                            invalidate_imp,
                            invalidate_types,
                        );
                    }
                }
            }
        });
    }

    fn install_view_cursor_updates(class: &AnyClass) -> bool {
        // SAFETY: Only add overrides on GPUIView. Preserve NSView's encodings
        // and leave a future upstream implementation in place.
        unsafe {
            let base = NSView::class() as *const AnyClass;
            let class = std::ptr::from_ref(class).cast_mut();
            let add = sel!(addCursorRect:cursor:);
            let update = sel!(cursorUpdate:);
            let add_method = ffi::class_getInstanceMethod(base, add);
            let update_method = ffi::class_getInstanceMethod(base, update);
            if add_method.is_null()
                || update_method.is_null()
                || ffi::class_getInstanceMethod(class, add) != add_method
                || ffi::class_getInstanceMethod(class, update) != update_method
            {
                return false;
            }
            ffi::class_addMethod(
                class,
                add,
                std::mem::transmute::<AddCursorRectFn, Imp>(view_add_cursor_rect),
                ffi::method_getTypeEncoding(add_method),
            )
            .as_bool()
                && ffi::class_addMethod(
                    class,
                    update,
                    std::mem::transmute::<CursorUpdateFn, Imp>(view_cursor_update),
                    ffi::method_getTypeEncoding(update_method),
                )
                .as_bool()
        }
    }

    pub(super) fn track_cursor_updates(view: &NSView) {
        use NSTrackingAreaOptions as Options;
        let options = Options::CursorUpdate | Options::ActiveInKeyWindow | Options::InVisibleRect;
        if VIEW_UPDATES_INSTALLED.get() != Some(&true)
            || view.class().name() != c"GPUIView"
            || view.trackingAreas().iter().any(|area| {
                area.options().contains(Options::CursorUpdate)
                    && area
                        .owner()
                        .as_deref()
                        .is_some_and(|owner| std::ptr::eq(owner, view.as_ref()))
            })
        {
            return;
        }
        // SAFETY: AppKit holds the owner weakly. The view owns the area, and
        // InVisibleRect follows resizes without rebuilding it on each frame.
        let area = unsafe {
            NSTrackingArea::initWithRect_options_owner_userInfo(
                NSTrackingArea::alloc(),
                NSRect::default(),
                options,
                Some(view),
                None,
            )
        };
        view.addTrackingArea(&area);
    }

    fn remember_cursor(owner: &AnyObject, cursor: &NSCursor) {
        // SAFETY: The association retains the cursor until replacement or
        // owner destruction. AppKit accesses the view on the main thread.
        unsafe {
            ffi::objc_setAssociatedObject(
                std::ptr::from_ref(owner).cast_mut(),
                (&raw const CURSOR_KEY).cast(),
                std::ptr::from_ref(cursor).cast_mut().cast(),
                ffi::OBJC_ASSOCIATION_RETAIN_NONATOMIC,
            );
        }
    }

    fn remembered_cursor(owner: &AnyObject) -> Option<Retained<NSCursor>> {
        // SAFETY: Only remember_cursor writes this key. Retain the object
        // across any reentrant AppKit work performed by NSCursor.set.
        unsafe {
            let cursor = ffi::objc_getAssociatedObject(owner, (&raw const CURSOR_KEY).cast());
            Retained::retain(cursor.cast_mut().cast())
        }
    }

    fn cursor_for_hit(view: &AnyObject, hit: &AnyObject) -> Option<Retained<NSCursor>> {
        if std::ptr::eq(view, hit) || hit.class().name() == c"GPUIOverlayView" {
            remembered_cursor(view)
        } else {
            None
        }
    }

    unsafe extern "C-unwind" fn view_add_cursor_rect(
        this: &NSView,
        _: Sel,
        rect: NSRect,
        cursor: *mut AnyObject,
    ) {
        // The pinned GPUIView registers exactly one full-view NSCursor in
        // resetCursorRects. Remember all styles, including arrow, without
        // re-entering GPUI's private window lock or duplicating its mapping.
        // SAFETY: The selector takes an NSCursor. Preserve normal registration.
        unsafe {
            if let Some(cursor) = cursor.cast::<NSCursor>().as_ref() {
                remember_cursor(this, cursor);
            }
            let _: () =
                msg_send![super(this, NSView::class()), addCursorRect: rect, cursor: cursor];
        }
    }

    unsafe extern "C-unwind" fn view_cursor_update(this: &NSView, _: Sel, event: &NSEvent) {
        // Ask AppKit who owns this point now. A visible webview or native
        // titlebar control must keep its own cursor, even if GPUI last painted
        // a pointing hand. A capturing overlay forwards input to GPUIView.
        if let Some(window) = this.window()
            && window.isKeyWindow()
            && let Some(content) = window.contentView()
            && let Some(root) = unsafe { content.superview() }
            && let Some(hit) =
                root.hitTest(root.convertPoint_fromView(event.locationInWindow(), None))
            && let Some(cursor) = cursor_for_hit(this, &hit)
        {
            cursor.set();
        }
        // Do not call NSView.cursorUpdate: here. Its default implementation
        // applies the view's full-size cursor rect even when a native child
        // owns the hit or the window has already lost key status.
    }

    #[test]
    fn cursor_updates_reuse_the_latest_style_per_view() {
        use objc2::runtime::NSObject;

        use objc2_app_kit::NSImage;

        // No NSApplication runs in the test harness, so system cursors such
        // as arrowCursor can be nil. Use two distinct native objects instead.
        let make_cursor = || {
            let image = NSImage::initWithSize(NSImage::alloc(), NSSize::new(8., 8.));
            NSCursor::initWithImage_hotSpot(NSCursor::alloc(), &image, NSPoint::default())
        };
        let first = NSObject::new();
        let second = NSObject::new();
        let native_child = NSObject::new();
        let a = make_cursor();
        let b = make_cursor();
        assert!(cursor_for_hit(&first, &first).is_none());
        remember_cursor(&first, &a);
        remember_cursor(&second, &b);
        for _ in 0..2 {
            assert!(std::ptr::eq(&*cursor_for_hit(&first, &first).unwrap(), &*a));
            assert!(std::ptr::eq(
                &*cursor_for_hit(&second, &second).unwrap(),
                &*b
            ));
            assert!(cursor_for_hit(&first, &native_child).is_none());
        }
        remember_cursor(&first, &b);
        assert!(std::ptr::eq(&*cursor_for_hit(&first, &first).unwrap(), &*b));
    }

    unsafe extern "C-unwind" fn overlay_add_cursor_rect(
        this: &NSView,
        cmd: Sel,
        rect: NSRect,
        cursor: *mut AnyObject,
    ) {
        let Some(orig_add) = ORIG_ADD_CURSOR_RECT.get() else {
            return;
        };
        let overlay_active = ORIG_OVERLAY_HIT_TEST.get().is_some_and(|hit_test| unsafe {
            !hit_test(this, sel!(hitTest:), NSPoint::new(0.0, 0.0)).is_null()
        });
        if overlay_active {
            unsafe { orig_add(this, cmd, rect, cursor) };
            return;
        }

        // When the overlay is pass-through, keep GPUI's cursor rect active on
        // every region outside visible native child views (WKWebView). That way
        // a tooltip popping up after 500 ms never flashes back to an arrow,
        // while visible webviews retain their own native web cursors.
        let cutouts = visible_native_sibling_cutouts(this);
        for strip in subtract_rects(rect, &cutouts) {
            unsafe { orig_add(this, cmd, strip, cursor) };
        }
    }

    unsafe extern "C-unwind" fn overlay_hit_test(
        this: &NSView,
        cmd: Sel,
        point: NSPoint,
    ) -> *mut NSView {
        let Some(orig_hit) = ORIG_OVERLAY_HIT_TEST.get() else {
            return std::ptr::null_mut();
        };
        let result = unsafe { orig_hit(this, cmd, point) };
        let active = !result.is_null();
        let changed = OVERLAY_ACTIVE_STATE.with_borrow_mut(|states| {
            let key = this as *const NSView as usize;
            let previous = states.insert(key, active);
            previous != Some(active)
        });
        if changed && let Some(window) = this.window() {
            window.invalidateCursorRectsForView(this);
        }
        result
    }

    unsafe extern "C-unwind" fn window_invalidate_cursor_rects_for_view(
        this: &NSWindow,
        cmd: Sel,
        view: *mut NSView,
    ) {
        let Some(orig) = ORIG_INVALIDATE_CURSOR_RECTS.get() else {
            return;
        };
        unsafe { orig(this, cmd, view) };

        let Some(view) = (unsafe { view.as_ref() }) else {
            return;
        };
        if view.class().name() != c"GPUIView" {
            return;
        }
        for subview in view.subviews().iter() {
            if subview.class().name() == c"GPUIOverlayView" {
                unsafe { orig(this, cmd, Retained::as_ptr(&subview).cast_mut()) };
            }
        }
    }

    fn visible_native_sibling_cutouts(overlay_view: &NSView) -> Vec<NSRect> {
        let Some(superview) = (unsafe { overlay_view.superview() }) else {
            return Vec::new();
        };
        let overlay_ptr = overlay_view as *const NSView;
        let mut cutouts = Vec::new();
        for sibling in superview.subviews().iter() {
            if std::ptr::eq(Retained::as_ptr(&sibling), overlay_ptr) {
                continue;
            }
            if sibling.class().name() == c"GPUIOverlayView" || sibling.isHidden() {
                continue;
            }
            let frame = overlay_view.convertRect_fromView(sibling.frame(), Some(&superview));
            if frame.size.width > 0.0 && frame.size.height > 0.0 {
                cutouts.push(frame);
            }
        }
        cutouts
    }

    pub(super) fn subtract_rects(rect: NSRect, cutouts: &[NSRect]) -> Vec<NSRect> {
        if rect.size.width <= 0.0 || rect.size.height <= 0.0 {
            return Vec::new();
        }
        let mut strips = vec![rect];
        for cutout in cutouts {
            let mut next = Vec::with_capacity(strips.len() + 3);
            for strip in strips {
                subtract_rect(strip, *cutout, &mut next);
            }
            strips = next;
            if strips.is_empty() {
                break;
            }
        }
        strips
    }

    fn subtract_rect(rect: NSRect, cutout: NSRect, out: &mut Vec<NSRect>) {
        let r_min_x = rect.origin.x;
        let r_max_x = rect.origin.x + rect.size.width;
        let r_min_y = rect.origin.y;
        let r_max_y = rect.origin.y + rect.size.height;

        let i_min_x = r_min_x.max(cutout.origin.x);
        let i_max_x = r_max_x.min(cutout.origin.x + cutout.size.width);
        let i_min_y = r_min_y.max(cutout.origin.y);
        let i_max_y = r_max_y.min(cutout.origin.y + cutout.size.height);

        if i_min_x >= i_max_x || i_min_y >= i_max_y {
            out.push(rect);
            return;
        }

        if i_min_y > r_min_y {
            out.push(NSRect::new(
                NSPoint::new(r_min_x, r_min_y),
                NSSize::new(r_max_x - r_min_x, i_min_y - r_min_y),
            ));
        }
        if r_max_y > i_max_y {
            out.push(NSRect::new(
                NSPoint::new(r_min_x, i_max_y),
                NSSize::new(r_max_x - r_min_x, r_max_y - i_max_y),
            ));
        }
        if i_min_x > r_min_x {
            out.push(NSRect::new(
                NSPoint::new(r_min_x, i_min_y),
                NSSize::new(i_min_x - r_min_x, i_max_y - i_min_y),
            ));
        }
        if r_max_x > i_max_x {
            out.push(NSRect::new(
                NSPoint::new(i_max_x, i_min_y),
                NSSize::new(r_max_x - i_max_x, i_max_y - i_min_y),
            ));
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::parse_boolean_setting;

    #[test]
    fn boolean_desktop_settings_are_parsed_case_insensitively() {
        assert_eq!(parse_boolean_setting(" true\n"), Some(true));
        assert_eq!(parse_boolean_setting("OFF"), Some(false));
        assert_eq!(parse_boolean_setting("default"), None);
    }

    #[test]
    fn embedded_linux_icon_decodes_at_desktop_size() {
        let icon = super::linux_app_icon().expect("embedded PNG should decode");

        assert_eq!(icon.dimensions(), (256, 256));
    }
}

#[cfg(all(test, target_os = "macos"))]
mod macos_tests {
    use std::{borrow::Cow, path::Path};

    use objc2::runtime::AnyClass;
    use objc2::{ClassType, ffi, sel};
    use objc2_app_kit::{NSView, NSWindow};
    use objc2_foundation::{NSPoint, NSRect, NSSize};

    use super::{
        install_scene_overlay_cursor_fix, macos_overlay_cursor::subtract_rects, termy_open_url,
    };

    fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
        NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
    }

    #[test]
    fn termy_projects_use_the_new_tab_deeplink() {
        let url = url::Url::parse(&termy_open_url(Path::new("/tmp/project +%")))
            .expect("Termy deeplink should be valid");

        assert_eq!(url.scheme(), "termy");
        assert_eq!(url.host_str(), Some("new"));
        assert_eq!(
            url.query_pairs().collect::<Vec<_>>(),
            vec![(Cow::Borrowed("dir"), Cow::Borrowed("/tmp/project +%"))]
        );
    }

    #[test]
    fn subtract_rects_carves_right_panel_webview_leaving_chrome_intact() {
        let window = rect(0.0, 0.0, 1200.0, 800.0);
        let webview = rect(800.0, 4.0, 396.0, 756.0);

        let strips = subtract_rects(window, &[webview]);
        // Bottom margin (0..4), top header/titlebar (760..800), left
        // main+sidebar (0..800), and right gutter (1196..1200).
        assert_eq!(
            strips,
            vec![
                rect(0.0, 0.0, 1200.0, 4.0),
                rect(0.0, 760.0, 1200.0, 40.0),
                rect(0.0, 4.0, 800.0, 756.0),
                rect(1196.0, 4.0, 4.0, 756.0),
            ]
        );
    }

    #[test]
    fn subtract_rects_handles_disjoint_and_full_cover_cutouts() {
        let window = rect(0.0, 0.0, 1000.0, 600.0);
        assert_eq!(
            subtract_rects(window, &[rect(1200.0, 0.0, 100.0, 100.0)]),
            vec![window]
        );
        assert!(subtract_rects(window, &[window]).is_empty());
    }

    #[test]
    fn scene_overlay_cursor_fix_wires_gpui_macos_classes() {
        install_scene_overlay_cursor_fix();
        // Idempotent on repeated calls.
        install_scene_overlay_cursor_fix();

        let gpui_view = AnyClass::get(c"GPUIView").expect("GPUIView should be registered");
        let overlay_view =
            AnyClass::get(c"GPUIOverlayView").expect("GPUIOverlayView should be registered");
        let gpui_window = AnyClass::get(c"GPUIWindow").expect("GPUIWindow should be registered");
        let imp_addr =
            |method| unsafe { ffi::method_getImplementation(method).map(|f| f as usize) };

        unsafe {
            let gpui_reset =
                ffi::class_getInstanceMethod(gpui_view as *const AnyClass, sel!(resetCursorRects));
            let overlay_reset = ffi::class_getInstanceMethod(
                overlay_view as *const AnyClass,
                sel!(resetCursorRects),
            );
            assert!(!gpui_reset.is_null());
            assert_eq!(
                imp_addr(overlay_reset),
                imp_addr(gpui_reset),
                "GPUIOverlayView must inherit GPUIView's resetCursorRects implementation"
            );

            let nsview_add = ffi::class_getInstanceMethod(
                NSView::class() as *const AnyClass,
                sel!(addCursorRect:cursor:),
            );
            for selector in [sel!(addCursorRect:cursor:), sel!(cursorUpdate:)] {
                let base = ffi::class_getInstanceMethod(NSView::class(), selector);
                let view = ffi::class_getInstanceMethod(gpui_view, selector);
                assert_ne!(
                    imp_addr(view),
                    imp_addr(base),
                    "GPUIView must handle {selector}"
                );
            }
            let overlay_add = ffi::class_getInstanceMethod(
                overlay_view as *const AnyClass,
                sel!(addCursorRect:cursor:),
            );
            assert_ne!(
                imp_addr(overlay_add),
                imp_addr(nsview_add),
                "GPUIOverlayView must override addCursorRect:cursor: to preserve webview cutouts"
            );

            let nswindow_invalidate = ffi::class_getInstanceMethod(
                NSWindow::class() as *const AnyClass,
                sel!(invalidateCursorRectsForView:),
            );
            let gpui_window_invalidate = ffi::class_getInstanceMethod(
                gpui_window as *const AnyClass,
                sel!(invalidateCursorRectsForView:),
            );
            assert_ne!(
                imp_addr(gpui_window_invalidate),
                imp_addr(nswindow_invalidate),
                "GPUIWindow must propagate invalidateCursorRectsForView: to GPUIOverlayView"
            );
        }
    }
}
