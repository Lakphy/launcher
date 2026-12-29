use gpui::{Action, App, KeyBinding, KeyBindingContextPredicate, Window};

/// A key binding whose `secondary-` modifier is ⌘ on macOS and Ctrl
/// elsewhere, resolved from the running platform. Panics on a malformed
/// literal, like `KeyBinding::new`.
pub fn key_binding<A: Action>(
    keystrokes: &str,
    action: A,
    context: Option<&str>,
    cx: &App,
) -> KeyBinding {
    let context = context.map(|context| {
        std::rc::Rc::new(
            KeyBindingContextPredicate::parse(context)
                .unwrap_or_else(|error| panic!("invalid key context {context:?}: {error}")),
        )
    });
    KeyBinding::load(keystrokes, Box::new(action), context, false, None, cx)
        .unwrap_or_else(|error| panic!("invalid key binding {keystrokes:?}: {error}"))
}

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
    static SHELL_TINT_VIEWS: std::cell::RefCell<
        std::collections::HashMap<usize, objc2::rc::Retained<objc2_app_kit::NSView>>,
    > = std::cell::RefCell::new(std::collections::HashMap::new());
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

        // Keep the shell lighter than the dark content card even over black,
        // and darker than the white card even over white.
        let (gray, alpha) = if dark { (0.16, 0.80) } else { (0.97, 0.82) };
        let tint = NSColor::colorWithSRGBRed_green_blue_alpha(gray, gray, gray, alpha);

        SHELL_TINT_VIEWS.with_borrow_mut(|views| {
            // Release tint views whose owning NSWindow has already closed.
            views.retain(|_, tint_view| tint_view.window().is_some());
            let window_key =
                std::ptr::from_ref::<objc2_app_kit::NSWindow>(native_window.as_ref()) as usize;
            let needs_new_view = views.get(&window_key).is_none_or(|tint_view| {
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
                views.insert(window_key, tint_view);
            }

            if let Some(layer) = views.get(&window_key).and_then(|tint_view| tint_view.layer()) {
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

/// Mouse selection granularity shared by text inputs and transcript selection:
/// single click selects characters, double click snaps to words, and triple
/// click snaps to newline-delimited paragraphs.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SelectionGranularity {
    #[default]
    Character,
    Word,
    Paragraph,
}

/// Clamp a byte offset into `text` and snap it down to a UTF-8 character
/// boundary so callers handling layout or arithmetic offsets never panic.
pub fn clamp_char_boundary(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

/// Byte range of the newline-delimited logical paragraph containing `offset`,
/// excluding its trailing `\n`. Shared by triple-click selection across text
/// inputs and transcript messages.
pub fn paragraph_range_at(text: &str, offset: usize) -> std::ops::Range<usize> {
    let offset = clamp_char_boundary(text, offset);
    let start = text[..offset].rfind('\n').map_or(0, |newline| newline + 1);
    let end = text[offset..]
        .find('\n')
        .map_or(text.len(), |newline| offset + newline);
    start..end
}

/// Byte range of the word or token under `offset` for double-click selection.
///
/// Only the logical line containing `offset` is tokenized so large files stay
/// O(line length) and clicking past the end of a line never swallows `\n`.
/// On macOS this delegates to CoreFoundation's `CFStringTokenizer`
/// (`kCFStringTokenizerUnitWordBoundary`), matching native macOS word selection
/// for CJK and script-mixed text; other platforms use Unicode UAX #29 word
/// boundaries.
pub fn word_range_at(text: &str, offset: usize) -> std::ops::Range<usize> {
    let offset = clamp_char_boundary(text, offset);
    let line_range = paragraph_range_at(text, offset);
    let line = &text[line_range.clone()];
    let local_offset = offset - line_range.start;
    if local_offset >= line.len() {
        return offset..offset;
    }

    #[cfg(target_os = "macos")]
    let local_range = macos_word_range_at(line, local_offset)
        .unwrap_or_else(|| unicode_word_range_at(line, local_offset));

    #[cfg(not(target_os = "macos"))]
    let local_range = unicode_word_range_at(line, local_offset);

    (line_range.start + local_range.start)..(line_range.start + local_range.end)
}

fn unicode_word_range_at(text: &str, offset: usize) -> std::ops::Range<usize> {
    use unicode_segmentation::UnicodeSegmentation;

    text.split_word_bound_indices()
        .find_map(|(index, segment)| {
            let range = index..index + segment.len();
            range.contains(&offset).then_some(range)
        })
        .unwrap_or(offset..offset)
}

#[cfg(target_os = "macos")]
fn macos_word_range_at(line: &str, offset: usize) -> Option<std::ops::Range<usize>> {
    use std::ffi::c_void;

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_CF_STRING_TOKENIZER_UNIT_WORD_BOUNDARY: usize = 4;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CFRange {
        location: isize,
        length: isize,
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithBytes(
            alloc: *const c_void,
            bytes: *const u8,
            num_bytes: isize,
            encoding: u32,
            is_external_representation: u8,
        ) -> *const c_void;
        fn CFStringGetLength(the_string: *const c_void) -> isize;
        fn CFStringTokenizerCreate(
            alloc: *const c_void,
            string: *const c_void,
            range: CFRange,
            options: usize,
            locale: *const c_void,
        ) -> *const c_void;
        fn CFStringTokenizerGoToTokenAtIndex(tokenizer: *const c_void, index: isize) -> usize;
        fn CFStringTokenizerGetCurrentTokenRange(tokenizer: *const c_void) -> CFRange;
        fn CFRelease(cf: *const c_void);
    }

    struct CfRef(*const c_void);

    impl Drop for CfRef {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CFRelease(self.0) };
            }
        }
    }

    let utf16_offset = isize::try_from(line[..offset].encode_utf16().count()).ok()?;
    let byte_len = isize::try_from(line.len()).ok()?;

    let cf_string = unsafe {
        CFStringCreateWithBytes(
            std::ptr::null(),
            line.as_ptr(),
            byte_len,
            K_CF_STRING_ENCODING_UTF8,
            0,
        )
    };
    if cf_string.is_null() {
        return None;
    }
    let cf_string = CfRef(cf_string);

    let utf16_len = unsafe { CFStringGetLength(cf_string.0) };
    if utf16_offset >= utf16_len {
        return None;
    }

    let tokenizer = unsafe {
        CFStringTokenizerCreate(
            std::ptr::null(),
            cf_string.0,
            CFRange {
                location: 0,
                length: utf16_len,
            },
            K_CF_STRING_TOKENIZER_UNIT_WORD_BOUNDARY,
            std::ptr::null(),
        )
    };
    if tokenizer.is_null() {
        return None;
    }
    let tokenizer = CfRef(tokenizer);

    let token_type = unsafe { CFStringTokenizerGoToTokenAtIndex(tokenizer.0, utf16_offset) };
    if token_type == 0 {
        return None;
    }
    let token_range = unsafe { CFStringTokenizerGetCurrentTokenRange(tokenizer.0) };
    if token_range.location < 0 || token_range.length <= 0 {
        return None;
    }

    let start_u16 = usize::try_from(token_range.location).ok()?;
    let end_u16 = usize::try_from(token_range.location.checked_add(token_range.length)?).ok()?;
    utf8_range_from_utf16(line, start_u16, end_u16)
}

#[cfg(target_os = "macos")]
fn utf8_range_from_utf16(
    text: &str,
    start_u16: usize,
    end_u16: usize,
) -> Option<std::ops::Range<usize>> {
    if start_u16 > end_u16 {
        return None;
    }
    let mut u16_pos = 0;
    let mut start_byte = (start_u16 == 0).then_some(0);
    let mut end_byte = (end_u16 == 0).then_some(0);
    for (byte_idx, ch) in text.char_indices() {
        if start_byte.is_none() && u16_pos == start_u16 {
            start_byte = Some(byte_idx);
        }
        u16_pos += ch.len_utf16();
        if end_byte.is_none() && u16_pos == end_u16 {
            end_byte = Some(byte_idx + ch.len_utf8());
            break;
        }
    }
    if start_byte.is_none() && u16_pos == start_u16 {
        start_byte = Some(text.len());
    }
    if end_byte.is_none() && u16_pos == end_u16 {
        end_byte = Some(text.len());
    }
    let start = start_byte?;
    let end = end_byte?;
    (start <= end && end <= text.len()).then_some(start..end)
}

#[cfg(test)]
mod text_boundary_tests {
    use super::{paragraph_range_at, word_range_at};

    #[test]
    fn word_and_paragraph_ranges_handle_unicode_and_line_breaks() {
        let text = "hello,  world 👋\nsecond line";

        assert_eq!(&text[word_range_at(text, 1)], "hello");
        assert_eq!(&text[word_range_at(text, 5)], ",");
        assert_eq!(&text[word_range_at(text, 6)], "  ");
        assert_eq!(&text[word_range_at(text, 9)], "world");
        assert_eq!(&text[word_range_at(text, 14)], "👋");
        // Clicking at a line break or past the end does not swallow `\n`.
        let newline = text.find('\n').unwrap();
        assert_eq!(word_range_at(text, newline), newline..newline);
        assert_eq!(word_range_at(text, text.len()), text.len()..text.len());

        // Mid-UTF-8 byte offsets snap down rather than panicking.
        let accented = "héllo wörld";
        assert_eq!(&accented[word_range_at(accented, 2)], "héllo");

        assert_eq!(&text[paragraph_range_at(text, 0)], "hello,  world 👋");
        assert_eq!(&text[paragraph_range_at(text, newline)], "hello,  world 👋");
        assert_eq!(&text[paragraph_range_at(text, newline + 1)], "second line");
        assert_eq!(&text[paragraph_range_at(text, text.len())], "second line");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_word_ranges_segment_cjk_words_natively() {
        let text = "深度研究一下代码，帮我看下客户端聊天输入框";
        let range = word_range_at(text, 0);
        let first_word = &text[range.clone()];
        assert!(
            first_word.chars().count() >= 2 && first_word.len() < text.len(),
            "expected a multi-character CJK word rather than a single char or whole sentence, got {first_word:?}"
        );
        // Clicking the second character of that word selects the same word.
        let second_char = first_word.chars().next().unwrap().len_utf8();
        assert_eq!(word_range_at(text, second_char), range);

        // Mixed CJK + ASCII keeps each script token separate.
        let mixed = "中文English测试123";
        let en_start = mixed.find("English").unwrap();
        assert_eq!(&mixed[word_range_at(mixed, en_start + 2)], "English");
        let num_start = mixed.find("123").unwrap();
        assert_eq!(&mixed[word_range_at(mixed, num_start)], "123");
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
