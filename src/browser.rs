//! Native browser surface for the right panel: a WKWebView on macOS, a
//! windowed WebView2 on Windows.
//!
//! Both are real native content the GPUI renderer does not own, so three
//! invariants keep them honest:
//!
//! - Geometry: the page area's layout is the native frame. On macOS GPUI's
//!   `NativeView` element applies it; on Windows the area syncs the child
//!   window from paint, deduplicated so an unchanged frame costs nothing.
//! - Visibility: [`Launcher`] recomputes "should the webview be on screen" once
//!   per frame — panel visible, Browser tab active, no settings page — and
//!   pushes it down here. On Windows the live view also swaps for a frozen
//!   snapshot while a menu or popover is open, because child windows draw
//!   above everything GPUI paints. macOS composites the page beneath GPUI's
//!   content, so menus simply draw over it.
//! - Threading: native callbacks arrive on the main run loop, possibly while
//!   GPUI is mid-update, so they never touch entities directly. Each handler
//!   records intent and schedules the entity update on the foreground
//!   executor.
//!
//! On macOS GPUI also owns keyboard routing: the page becomes first responder
//! exactly when its `NativeView` focus handle is focused. Windows keeps two
//! focus systems that this module reconciles by hand. [`host`] carries the
//! detail.
//!
//! [`Launcher`]: crate::app::Launcher

use std::rc::Rc;

use gpui::{
    App, Context, Div, Entity, FocusHandle, Focusable, IntoElement, Render, SharedString,
    Subscription, Window, div, prelude::*, px,
};
#[cfg(any(target_os = "macos", target_os = "windows"))]
use gpui::{AsyncApp, ForegroundExecutor, WeakEntity};
#[cfg(target_os = "windows")]
use gpui::{ObjectFit, canvas, img};

use crate::input::{InputEvent, TextInput};
use crate::theme::{Theme, sp};
use crate::ui::icon;
use crate::ui::text_field::TextField;
use crate::{
    BrowserBack, BrowserDevtools, BrowserForward, BrowserHardReload, BrowserReload, BrowserStop,
    FocusBrowserAddress, WebviewCopy, WebviewCut, WebviewPaste, WebviewSelectAll,
};

const TOOLBAR_HEIGHT: f32 = 42.0;

/// WKWebView is sampled on the shared pulse. A second animation between
/// readings would wake the browser view at the display's full refresh rate.
fn browser_load_progress(progress: f64, theme: Theme) -> gpui::AnyElement {
    let value = ((progress.clamp(0.04, 1.0) * 1000.0).round() / 10.0) as f32;
    crate::ui::motion::meter_reading(
        value,
        gpui_component::progress::Progress::new("browser-load-progress")
            .accessibility_label(tr!("common.loading"))
            .value(value)
            .color(theme.accent)
            .absolute()
            .bottom_0()
            .left_0()
            .h(px(2.0)),
    )
}

/// Mirror Safari's UA so sites serve the webview their real desktop build.
#[cfg(target_os = "macos")]
const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) \
     AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.5 Safari/605.1.15";

/// Never hand the desktop webview a URL that names the connected host.
pub(crate) struct HostNavigation(pub String);

impl gpui::EventEmitter<HostNavigation> for BrowserView {}

fn is_host_navigation(target: &str) -> bool {
    url::Url::parse(target)
        .is_ok_and(|url| url.scheme() == "file" || crate::md::host::is_host_preview(&url))
}

/// What the address input resolves to when the user submits it.
#[derive(Debug, PartialEq, Eq)]
enum AddressTarget {
    Url(String),
    Search(String),
}

/// Safari-style omnibox resolution: explicit schemes pass through, host-like
/// text gets a scheme guessed for it, anything else becomes a web search.
fn resolve_address(raw: &str) -> Option<AddressTarget> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let has_scheme = trimmed.split_once(':').is_some_and(|(scheme, rest)| {
        !scheme.is_empty()
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
            && scheme
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic())
            && (rest.starts_with("//") || matches!(scheme, "about" | "data" | "mailto" | "file"))
    });
    if has_scheme {
        return Some(AddressTarget::Url(trimmed.to_owned()));
    }

    if trimmed.contains(char::is_whitespace) {
        return Some(AddressTarget::Search(trimmed.to_owned()));
    }

    // Let the URL parser recognize IPv6 and shortened loopback spellings
    // before interpreting a colon as a host / port separator.
    let local_url = format!("http://{trimmed}");
    if is_host_navigation(&local_url) {
        return Some(AddressTarget::Url(local_url));
    }
    let authority = trimmed.split(['/', '?', '#']).next().unwrap_or(trimmed);
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => {
            (host, true)
        }
        Some(_) => return Some(AddressTarget::Search(trimmed.to_owned())),
        None => (authority, false),
    };
    let is_ip = !host.is_empty()
        && host.chars().all(|c| c.is_ascii_digit() || c == '.')
        && host.split('.').count() == 4;
    let is_local = host.eq_ignore_ascii_case("localhost") || is_ip;
    let host_like = is_local
        || (host.contains('.')
            && !host.starts_with('.')
            && !host.ends_with('.')
            && host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-')));

    if !host_like {
        return Some(AddressTarget::Search(trimmed.to_owned()));
    }
    // Dev servers rarely speak TLS; the public web rarely speaks anything else.
    let scheme = if is_local || (port && host.eq_ignore_ascii_case("localhost")) {
        "http"
    } else {
        "https"
    };
    Some(AddressTarget::Url(format!("{scheme}://{trimmed}")))
}

fn search_url(query: &str) -> String {
    let mut encoded = String::with_capacity(query.len() * 3);
    for byte in query.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(byte as char)
            }
            b' ' => encoded.push('+'),
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    format!("https://www.google.com/search?q={encoded}")
}

fn is_secure_url(url: &str) -> bool {
    url.starts_with("https://")
}

/// The address bar hides `https://` the way Safari does; everything else —
/// including `http://` — stays visible because it is information.
fn display_url(url: &str) -> &str {
    url.strip_prefix("https://").unwrap_or(url)
}

#[cfg(target_os = "macos")]
mod host {
    use std::cell::Cell;
    use std::ptr::NonNull;

    use anyhow::Context as _;
    use gpui::{App, NativeView, Window};
    use objc2::msg_send;
    use objc2::rc::Retained;
    use objc2_app_kit::NSView;
    use objc2_web_kit::WKWebView;
    use wry::WebViewExtMacOS;

    /// The wry webview, handed to GPUI as a [`NativeView`]: GPUI composites
    /// it beneath its own content, owns its frame and visibility, and moves
    /// the first responder to it exactly when its focus handle is focused.
    pub(super) struct WebviewHost {
        /// Placed first so GPUI detaches the view before wry tears it down.
        pub native: NativeView,
        pub webview: wry::WebView,
        wk: Retained<WKWebView>,
        suspended: Cell<bool>,
    }

    impl WebviewHost {
        pub fn new(
            webview: wry::WebView,
            window: &mut Window,
            cx: &mut App,
        ) -> anyhow::Result<Self> {
            let wk: Retained<WKWebView> = Retained::into_super(webview.webview());
            // Clip the native webview's bottom corners concentrically with the
            // floating right-panel card so pages never poke past the card edge.
            wk.setWantsLayer(true);
            if let Some(layer) = wk.layer() {
                let inner_radius =
                    crate::ui::tokens::radius::concentric(crate::ui::tokens::radius::LG, 1.0)
                        as f64;
                // `objc2-quartz-core`'s typed `setCornerRadius` is gated on
                // `objc2-core-foundation`; send the selector directly with
                // 64-bit `CGFloat` (`f64`).
                let _: () = unsafe { msg_send![&*layer, setCornerRadius: inner_radius] };
                layer.setMasksToBounds(true);
                let bottom_corners = if wk.isFlipped() {
                    objc2_quartz_core::CACornerMask::LayerMinXMaxYCorner
                        | objc2_quartz_core::CACornerMask::LayerMaxXMaxYCorner
                } else {
                    objc2_quartz_core::CACornerMask::LayerMinXMinYCorner
                        | objc2_quartz_core::CACornerMask::LayerMaxXMinYCorner
                };
                layer.setMaskedCorners(bottom_corners);
            }
            // wry installs the child in GPUI's view; `NativeView` needs it
            // outside any hierarchy so it can parent it itself.
            wk.removeFromSuperview();
            let view: &NSView = &wk;
            let native = unsafe { NativeView::new(NonNull::from(view).cast(), window, cx) }
                .context("GPUI could not host the webview")?;
            crate::reserve_browser_shortcuts(&native);
            Ok(Self {
                native,
                webview,
                wk,
                suspended: Cell::new(false),
            })
        }

        pub fn mark_suspended(&self) {
            self.suspended.set(true);
        }

        pub fn is_suspended(&self) -> bool {
            self.suspended.get()
        }

        pub fn wk(&self) -> &WKWebView {
            &self.wk
        }

        pub fn ns_view(&self) -> &NSView {
            &self.wk
        }
    }

    impl Drop for WebviewHost {
        fn drop(&mut self) {
            // Halt in-flight loads and timers before `wry::WebView` removes the
            // view from its superview so WebKit can reclaim the page promptly.
            if objc2::MainThreadMarker::new().is_some() {
                unsafe { self.wk.stopLoading() };
            }
        }
    }
}

#[cfg(target_os = "windows")]
mod host {
    //! WebView2 hosted as a windowed child of GPUI's `HWND`.
    //!
    //! GPUI's D3D11 renderer presents through DirectComposition beneath the
    //! window's child windows, so the page draws above everything GPUI
    //! paints. The page therefore owns its own input, cursor, keyboard and
    //! IME natively, and the surface only steps aside when a GPUI menu or
    //! popover needs the pixels: it swaps the live page for a
    //! `CapturePreview` snapshot and hides the controller until the overlay
    //! closes.

    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use gpui::{Bounds, Pixels};
    use webview2_com::Microsoft::Web::WebView2::Win32::*;
    use webview2_com::{
        CapturePreviewCompletedHandler, CreateCoreWebView2ControllerCompletedHandler,
        CreateCoreWebView2EnvironmentCompletedHandler, DocumentTitleChangedEventHandler,
        FocusChangedEventHandler, MoveFocusRequestedEventHandler, NavigationCompletedEventHandler,
        NavigationStartingEventHandler, NewWindowRequestedEventHandler, SourceChangedEventHandler,
        take_pwstr,
    };
    use windows::Win32::Foundation::{E_FAIL, HGLOBAL, HWND, RECT};
    use windows::Win32::System::Com::StructuredStorage::{
        CreateStreamOnHGlobal, GetHGlobalFromStream,
    };
    use windows::Win32::System::Com::{IStream, STREAM_SEEK_END};
    use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
    use windows::core::{BOOL, HSTRING, Interface, PCWSTR, PWSTR};

    use super::PageLoad;

    /// Entity updates the page pushes back into [`super::BrowserView`]. Each
    /// is called on the UI thread from a WebView2 event and hops through
    /// `Deferred`, so none may assume the app is un-borrowed.
    pub(super) struct Callbacks {
        pub page_load: Box<dyn Fn(PageLoad, String)>,
        pub url_changed: Box<dyn Fn(String)>,
        pub title: Box<dyn Fn(String)>,
        pub open_url: Box<dyn Fn(String)>,
        pub focus_changed: Box<dyn Fn()>,
    }

    /// Delivers the finished host — or the reason there isn't one — exactly
    /// once, from whichever of the two creation callbacks gets there first.
    type Ready = Rc<RefCell<Option<Box<dyn FnOnce(Result<Rc<WebviewHost>, String>)>>>>;

    fn deliver(ready: &Ready, outcome: Result<Rc<WebviewHost>, String>) {
        if let Some(ready) = ready.borrow_mut().take() {
            ready(outcome);
        }
    }

    /// Where WebView2 keeps its profile: per-user, beside the rest of Launcher's
    /// data, so a per-user install never needs to write into its own
    /// program directory.
    fn user_data_folder() -> Option<HSTRING> {
        let path = dirs::data_local_dir()?
            .join(launcher_protocol::identity::DATA_DIRECTORY_NAME)
            .join("WebView2");
        std::fs::create_dir_all(&path).ok()?;
        Some(HSTRING::from(path.as_path()))
    }

    /// The committed URL, or an empty string when WebView2 has none yet.
    fn source_of(webview: &ICoreWebView2) -> String {
        let mut uri = PWSTR::null();
        match unsafe { webview.Source(&mut uri) } {
            Ok(()) => take_pwstr(uri),
            Err(_) => String::new(),
        }
    }

    /// Hand the keyboard back to GPUI's window.
    fn focus_window(parent: isize) {
        use windows_sys::Win32::Foundation::HWND as SysHwnd;
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus;

        unsafe { SetFocus(parent as SysHwnd) };
    }

    /// Everything written into an `HGLOBAL`-backed stream, wherever its
    /// cursor was left.
    fn stream_bytes(stream: &IStream) -> windows::core::Result<Vec<u8>> {
        let mut written = 0u64;
        unsafe { stream.Seek(0, STREAM_SEEK_END, Some(&mut written)) }?;
        if written == 0 {
            return Ok(Vec::new());
        }
        let memory: HGLOBAL = unsafe { GetHGlobalFromStream(stream) }?;
        let data = unsafe { GlobalLock(memory) };
        if data.is_null() {
            return Err(E_FAIL.into());
        }
        let bytes =
            unsafe { std::slice::from_raw_parts(data.cast::<u8>(), written as usize) }.to_vec();
        let _ = unsafe { GlobalUnlock(memory) };
        Ok(bytes)
    }

    /// The `ICoreWebView2` behind the surface, exposing the same handful of
    /// operations the macOS host does so the shared call sites in
    /// [`super::BrowserView`] stay platform-free.
    pub(super) struct Webview(ICoreWebView2);

    impl Webview {
        pub fn can_go_back(&self) -> windows::core::Result<bool> {
            let mut value = BOOL(0);
            unsafe { self.0.CanGoBack(&mut value) }?;
            Ok(value.as_bool())
        }

        pub fn can_go_forward(&self) -> windows::core::Result<bool> {
            let mut value = BOOL(0);
            unsafe { self.0.CanGoForward(&mut value) }?;
            Ok(value.as_bool())
        }

        pub fn go_back(&self) -> windows::core::Result<()> {
            unsafe { self.0.GoBack() }
        }

        pub fn go_forward(&self) -> windows::core::Result<()> {
            unsafe { self.0.GoForward() }
        }

        pub fn reload(&self) -> windows::core::Result<()> {
            unsafe { self.0.Reload() }
        }

        pub fn stop(&self) -> windows::core::Result<()> {
            unsafe { self.0.Stop() }
        }

        pub fn load_url(&self, url: &str) -> windows::core::Result<()> {
            unsafe { self.0.Navigate(&HSTRING::from(url)) }
        }

        /// Fire and forget: nothing in the surface reads a script's result,
        /// and passing no completion handler keeps the call synchronous from
        /// the caller's point of view.
        pub fn evaluate_script(&self, script: &str) -> windows::core::Result<()> {
            unsafe { self.0.ExecuteScript(&HSTRING::from(script), None) }
        }

        /// WebView2 has no "close" or "is open" counterpart — the devtools
        /// window is the user's from here on.
        pub fn open_devtools(&self) -> windows::core::Result<()> {
            unsafe { self.0.OpenDevToolsWindow() }
        }

        /// Encode the current page as PNG and hand the bytes back on the UI
        /// thread. `None` when WebView2 could not produce a frame.
        pub fn capture_preview(&self, done: Box<dyn FnOnce(Option<Vec<u8>>)>) {
            let stream = match unsafe { CreateStreamOnHGlobal(HGLOBAL::default(), true) } {
                Ok(stream) => stream,
                Err(_) => return done(None),
            };
            let done = Rc::new(RefCell::new(Some(done)));
            let handler = CapturePreviewCompletedHandler::create(Box::new({
                let stream = stream.clone();
                let done = done.clone();
                move |result| {
                    let bytes = result.and_then(|()| stream_bytes(&stream)).ok();
                    if let Some(done) = done.borrow_mut().take() {
                        done(bytes);
                    }
                    Ok(())
                }
            }));
            let started = unsafe {
                self.0.CapturePreview(
                    COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
                    &stream,
                    &handler,
                )
            };
            if started.is_err()
                && let Some(done) = done.borrow_mut().take()
            {
                done(None);
            }
        }
    }

    pub(super) struct WebviewHost {
        pub(super) webview: Webview,
        controller: ICoreWebView2Controller,
        /// GPUI's window, the controller's parent and keyboard fallback.
        parent: isize,
        last_bounds: Cell<Option<RECT>>,
        scale: Cell<f32>,
        visible: Cell<bool>,
        focused: Rc<Cell<bool>>,
    }

    impl WebviewHost {
        /// Build a windowed WebView2 inside GPUI's window and hand it back
        /// once it exists.
        ///
        /// Creation is genuinely asynchronous — the environment and the
        /// controller each complete on a posted message — and it stays that
        /// way here. webview2-com offers `wait_for_async_operation`, which
        /// pumps a nested message loop, but running one from inside an entity
        /// update invites a re-entrant `WM_PAINT` and a panicking borrow. The
        /// surface simply has no host for the first few frames, which it
        /// already handles.
        pub fn create(
            parent: isize,
            callbacks: Callbacks,
            ready: Box<dyn FnOnce(Result<Rc<WebviewHost>, String>)>,
        ) {
            let ready: Ready = Rc::new(RefCell::new(Some(ready)));
            let Some(user_data) = user_data_folder() else {
                deliver(&ready, Err("no local application data folder".to_owned()));
                return;
            };

            let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new({
                let ready = ready.clone();
                move |result, environment| {
                    match result.and_then(|()| environment.ok_or_else(|| E_FAIL.into())) {
                        Ok(environment) => create_controller(parent, environment, callbacks, ready),
                        Err(error) => deliver(&ready, Err(error.to_string())),
                    }
                    Ok(())
                }
            }));

            let created = unsafe {
                CreateCoreWebView2EnvironmentWithOptions(
                    PCWSTR::null(),
                    &user_data,
                    None::<&ICoreWebView2EnvironmentOptions>,
                    &handler,
                )
            };
            if let Err(error) = created {
                deliver(&ready, Err(error.to_string()));
            }
        }

        /// Called from the element's paint callback every frame, so an
        /// unchanged rect must cost nothing.
        ///
        /// GPUI's window coordinates are its client area, which is where a
        /// child window is positioned, and WebView2 bounds are device pixels
        /// (`COREWEBVIEW2_BOUNDS_MODE_USE_RAW_PIXELS`, the default).
        pub fn sync_bounds(&self, bounds: Bounds<Pixels>, scale: f32) {
            if self.scale.replace(scale) != scale
                && let Ok(controller) = self.controller.cast::<ICoreWebView2Controller3>()
            {
                let _ = unsafe { controller.SetRasterizationScale(scale as f64) };
            }

            let device = bounds.to_device_pixels(scale);
            let rect = RECT {
                left: device.origin.x.0,
                top: device.origin.y.0,
                right: device.origin.x.0 + device.size.width.0.max(0),
                bottom: device.origin.y.0 + device.size.height.0.max(0),
            };
            if self.last_bounds.get() == Some(rect) {
                return;
            }
            self.last_bounds.set(Some(rect));
            let _ = unsafe { self.controller.SetBounds(rect) };
        }

        pub fn set_visible(&self, visible: bool) {
            if self.visible.replace(visible) == visible {
                return;
            }
            // Hand the keyboard back before hiding, not after: a hidden page
            // that still owns focus swallows every key GPUI expects.
            if !visible && self.focused.get() {
                focus_window(self.parent);
            }
            let _ = unsafe { self.controller.SetIsVisible(visible) };
        }

        /// Whether the keyboard currently belongs to the page, from the
        /// controller's documented `GotFocus`/`LostFocus` signal.
        pub fn native_focus_within(&self) -> bool {
            self.focused.get()
        }

        pub fn focus_page(&self) {
            let _ = unsafe {
                self.controller
                    .MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC)
            };
        }

        pub fn focus_parent(&self) {
            focus_window(self.parent);
        }
    }

    impl Drop for WebviewHost {
        fn drop(&mut self) {
            // Without this the browser process outlives the tab.
            let _ = unsafe { self.controller.Close() };
        }
    }

    /// Second half of [`WebviewHost::create`]: the environment exists, so ask
    /// it for a controller parented to GPUI's window.
    fn create_controller(
        parent: isize,
        environment: ICoreWebView2Environment,
        callbacks: Callbacks,
        ready: Ready,
    ) {
        let handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new({
            let ready = ready.clone();
            move |result, controller| {
                let outcome = result
                    .and_then(|()| controller.ok_or_else(|| E_FAIL.into()))
                    .and_then(|controller| attach(parent, controller, callbacks));
                deliver(&ready, outcome.map_err(|error| error.to_string()));
                Ok(())
            }
        }));

        let created =
            unsafe { environment.CreateCoreWebView2Controller(HWND(parent as *mut _), &handler) };
        if let Err(error) = created {
            deliver(&ready, Err(error.to_string()));
        }
    }

    /// Subscribe a freshly created controller to everything the surface
    /// renders from.
    fn attach(
        parent: isize,
        controller: ICoreWebView2Controller,
        callbacks: Callbacks,
    ) -> windows::core::Result<Rc<WebviewHost>> {
        // The page starts hidden and empty; the surface shows it once its tab
        // is visible and something has been navigated to.
        unsafe { controller.SetIsVisible(false) }?;
        if let Ok(controller) = controller.cast::<ICoreWebView2Controller3>() {
            // GPUI owns DPI: it already re-lays-out and re-renders on a scale
            // change, and `sync_bounds` pushes the new factor down.
            let _ = unsafe { controller.SetShouldDetectMonitorScaleChanges(false) };
        }

        let webview = unsafe { controller.CoreWebView2() }?;
        // The toolbar has a devtools button, so make sure the runtime agrees
        // they are available. Everything else stays at WebView2's defaults.
        if let Ok(settings) = unsafe { webview.Settings() } {
            let _ = unsafe { settings.SetAreDevToolsEnabled(true) };
        }

        let Callbacks {
            page_load,
            url_changed,
            title,
            open_url,
            focus_changed,
        } = callbacks;
        // The surface reconciles the two focus systems from `render`, so a
        // focus move that renders nothing on its own still has to ask for a
        // frame or it is only noticed the next time something else does.
        let focus_changed = Rc::new(focus_changed);
        let page_load = Rc::new(page_load);
        let focused = Rc::new(Cell::new(false));
        let mut token = 0i64;

        let open_url = Rc::new(open_url);
        let started = NavigationStartingEventHandler::create(Box::new({
            let page_load = page_load.clone();
            let open_url = open_url.clone();
            move |_, args| {
                let mut uri = PWSTR::null();
                let uri = match args.as_ref() {
                    Some(args) if unsafe { args.Uri(&mut uri) }.is_ok() => take_pwstr(uri),
                    _ => String::new(),
                };
                if super::is_host_navigation(&uri) {
                    if let Some(args) = args {
                        unsafe { args.SetCancel(true) }?;
                    }
                    open_url(uri);
                    return Ok(());
                }
                page_load(PageLoad::Started, uri);
                Ok(())
            }
        }));
        unsafe { webview.add_NavigationStarting(&started, &mut token) }?;

        let completed = NavigationCompletedEventHandler::create(Box::new({
            let page_load = page_load.clone();
            move |webview, _| {
                let url = webview.as_ref().map(source_of).unwrap_or_default();
                page_load(PageLoad::Finished, url);
                Ok(())
            }
        }));
        unsafe { webview.add_NavigationCompleted(&completed, &mut token) }?;

        // Same-document navigation — a router pushing state — never reaches
        // `NavigationCompleted`, so the address bar and the back button would
        // go stale without this.
        let source = SourceChangedEventHandler::create(Box::new(move |webview, _| {
            if let Some(webview) = webview.as_ref() {
                url_changed(source_of(webview));
            }
            Ok(())
        }));
        unsafe { webview.add_SourceChanged(&source, &mut token) }?;

        let document_title =
            DocumentTitleChangedEventHandler::create(Box::new(move |webview, _| {
                let mut value = PWSTR::null();
                if let Some(webview) = webview.as_ref()
                    && unsafe { webview.DocumentTitle(&mut value) }.is_ok()
                {
                    title(take_pwstr(value));
                }
                Ok(())
            }));
        unsafe { webview.add_DocumentTitleChanged(&document_title, &mut token) }?;

        // One surface, one page: pop-ups and `target="_blank"` links navigate
        // in place instead of spawning windows.
        let new_window = NewWindowRequestedEventHandler::create(Box::new(move |_, args| {
            if let Some(args) = args.as_ref() {
                let mut uri = PWSTR::null();
                if unsafe { args.Uri(&mut uri) }.is_ok() {
                    open_url(take_pwstr(uri));
                }
                let _ = unsafe { args.SetHandled(true) };
            }
            Ok(())
        }));
        unsafe { webview.add_NewWindowRequested(&new_window, &mut token) }?;

        let got_focus = FocusChangedEventHandler::create(Box::new({
            let focused = focused.clone();
            let focus_changed = focus_changed.clone();
            move |_, _| {
                focused.set(true);
                focus_changed();
                Ok(())
            }
        }));
        unsafe { controller.add_GotFocus(&got_focus, &mut token) }?;

        let lost_focus = FocusChangedEventHandler::create(Box::new({
            let focused = focused.clone();
            let focus_changed = focus_changed.clone();
            move |_, _| {
                focused.set(false);
                focus_changed();
                Ok(())
            }
        }));
        unsafe { controller.add_LostFocus(&lost_focus, &mut token) }?;

        // Tab off the last control in the page: hand the keyboard back to
        // GPUI rather than let WebView2 cycle inside itself forever.
        let move_focus = MoveFocusRequestedEventHandler::create(Box::new({
            let focused = focused.clone();
            move |_, args| {
                focused.set(false);
                focus_changed();
                focus_window(parent);
                if let Some(args) = args.as_ref() {
                    let _ = unsafe { args.SetHandled(true) };
                }
                Ok(())
            }
        }));
        unsafe { controller.add_MoveFocusRequested(&move_focus, &mut token) }?;

        Ok(Rc::new(WebviewHost {
            webview: Webview(webview),
            controller,
            parent,
            last_bounds: Cell::new(None),
            scale: Cell::new(0.0),
            visible: Cell::new(false),
            focused,
        }))
    }
}

/// GPUI's `HWND`, or zero when the window has no native handle yet.
#[cfg(target_os = "windows")]
fn window_hwnd(window: &Window) -> isize {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    // GPUI has its own inherent `window_handle`, so the trait method needs
    // naming explicitly.
    match HasWindowHandle::window_handle(window).map(|handle| handle.as_raw()) {
        Ok(RawWindowHandle::Win32(handle)) => handle.hwnd.get(),
        _ => 0,
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod host {
    /// Linux has no embedding path: wry's WebKitGTK backend accepts an Xlib
    /// parent only and needs a GTK main loop, and GPUI's Linux backend is
    /// neither GTK nor guaranteed to be X11.
    pub(super) struct WebviewHost;
}

use host::WebviewHost;

/// Schedules entity updates from webview delegate callbacks. The callbacks run
/// on the main thread but can fire while GPUI holds the app borrow, so the
/// update always takes the next executor turn instead of re-entering.
#[derive(Clone)]
#[cfg(any(target_os = "macos", target_os = "windows"))]
struct Deferred {
    executor: ForegroundExecutor,
    cx: AsyncApp,
    view: WeakEntity<BrowserView>,
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
impl Deferred {
    fn update(&self, f: impl FnOnce(&mut BrowserView, &mut Context<BrowserView>) + 'static) {
        let mut cx = self.cx.clone();
        let view = self.view.clone();
        self.executor
            .spawn(async move {
                let _ = view.update(&mut cx, f);
            })
            .detach();
    }
}

pub struct BrowserView {
    focus_handle: FocusHandle,
    address: Entity<TextInput>,
    host: Option<Rc<WebviewHost>>,
    /// Why the webview could not be created, shown in place of the page.
    host_error: Option<String>,
    /// Incremented whenever the native host is suspended so stale callbacks
    /// queued from a previous `WKWebView` / `WebView2` instance are ignored.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    host_generation: u64,
    /// True while WebView2's async environment/controller creation is in flight.
    #[cfg(target_os = "windows")]
    host_creating: bool,
    /// Somewhere to navigate to as soon as the host lands. WebView2's
    /// controller is created asynchronously, so the surface can be asked to
    /// open a URL before it has anything to open it in.
    #[cfg(target_os = "windows")]
    pending_url: Option<String>,
    #[cfg(target_os = "windows")]
    pending_focus: bool,
    /// A navigation has been requested at least once: the surface shows the
    /// page area instead of the start hint, and the native view may be shown.
    navigation_requested: bool,
    current_url: Option<String>,
    page_title: Option<String>,
    loading: bool,
    can_go_back: bool,
    can_go_forward: bool,
    /// The user has edited the address since it last echoed the page, so page
    /// navigations must not clobber the field until they commit or cancel.
    address_dirty: bool,
    /// Whether the page's `NativeView` is painted this frame; GPUI hides the
    /// native view in any frame it is not.
    #[cfg(target_os = "macos")]
    page_shown: bool,
    /// Focus the page on the next frame. Focusing a `NativeView` needs the
    /// window, which navigation callbacks do not have.
    #[cfg(target_os = "macos")]
    page_focus_requested: bool,
    /// Native-focus edge detection: whether the webview held the native
    /// keyboard as of the last frame.
    #[cfg(target_os = "windows")]
    was_natively_focused: bool,
    /// GPUI-focus edge detection: the window's focused handle last frame.
    #[cfg(target_os = "windows")]
    last_window_focus: Option<FocusHandle>,
    #[cfg(target_os = "windows")]
    occluded: bool,
    /// Frozen page pixels drawn while a GPUI overlay is open above the panel.
    /// A `RenderImage` rather than an encoded `Image`: encoded images decode
    /// through the async asset pipeline, whose first paint is empty — the
    /// swap must paint the very frame the live view hides or it blinks.
    #[cfg(target_os = "windows")]
    snapshot: Option<std::sync::Arc<gpui::RenderImage>>,
    #[cfg(target_os = "windows")]
    snapshot_pending: bool,
    /// Discards snapshot completions that land after their occlusion ended.
    #[cfg(target_os = "windows")]
    snapshot_epoch: u64,
    /// True once a post-render `window.defer` resume has been scheduled for
    /// this suspended tab, preventing duplicate deferred creations.
    resume_scheduled: bool,
    _subscriptions: Vec<Subscription>,
}

impl BrowserView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let address = cx.new(|cx| {
            TextInput::new(window, cx)
                .tab_stop()
                .select_all_on_focus_click()
                .placeholder(tr!("input.search_or_enter_address"))
        });

        let submit_subscription = cx.subscribe_in(
            &address,
            window,
            |this: &mut Self, address, event: &InputEvent, window, cx| match event {
                InputEvent::Submit(text) => this.navigate_to_input(text.clone(), window, cx),
                // Search-mode fields never emit a steer; nothing to do here.
                InputEvent::Edited => {
                    // Edits from the page echo itself also land here (events
                    // flush after the update that set the content), so dirty
                    // is derived, not latched: the field is dirty exactly
                    // while it shows something other than the page's URL.
                    let shown = this.current_url.as_deref().map(display_url).unwrap_or("");
                    this.address_dirty = address.read(cx).content() != shown;
                }
                InputEvent::Focus => {}
                InputEvent::BackspaceOnEmpty => {}
            },
        );

        let focus_handle = cx.focus_handle();
        #[cfg_attr(not(target_os = "windows"), allow(unused_mut))]
        let mut subscriptions = vec![submit_subscription];
        #[cfg(target_os = "windows")]
        subscriptions.extend(Self::reclaim_keyboard_on_focus_moves(
            &focus_handle,
            &address,
            window,
            cx,
        ));

        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let host_error = Some(tr!("browser.unavailable_on_platform"));
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        let host_error = None;

        // Do not allocate a native WKWebView / WebView2 until the user actually
        // navigates to a URL: an empty browser tab renders a pure GPUI start
        // page and costs zero browser process memory.
        Self {
            focus_handle,
            address,
            host: None,
            host_error,
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            host_generation: 0,
            #[cfg(target_os = "windows")]
            host_creating: false,
            #[cfg(target_os = "windows")]
            pending_url: None,
            #[cfg(target_os = "windows")]
            pending_focus: false,
            navigation_requested: false,
            current_url: None,
            page_title: None,
            loading: false,
            can_go_back: false,
            can_go_forward: false,
            address_dirty: false,
            #[cfg(target_os = "macos")]
            page_shown: false,
            #[cfg(target_os = "macos")]
            page_focus_requested: false,
            #[cfg(target_os = "windows")]
            was_natively_focused: false,
            #[cfg(target_os = "windows")]
            last_window_focus: None,
            #[cfg(target_os = "windows")]
            occluded: false,
            #[cfg(target_os = "windows")]
            snapshot: None,
            #[cfg(target_os = "windows")]
            snapshot_pending: false,
            #[cfg(target_os = "windows")]
            snapshot_epoch: 0,
            resume_scheduled: false,
            _subscriptions: subscriptions,
        }
    }

    /// GPUI focus moves are invisible to render-time reconciliation when
    /// they don't re-render this view (focusing the address bar only
    /// re-renders the input entity; focusing the chat composer renders
    /// nothing of ours), so the reclaim rides the window's focus listeners,
    /// which fire on every focus change.
    #[cfg(target_os = "windows")]
    fn reclaim_keyboard_on_focus_moves(
        focus_handle: &FocusHandle,
        address: &Entity<TextInput>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> [Subscription; 2] {
        let address_focus = address.read(cx).focus();
        let weak_for_focus_in = cx.entity().downgrade();
        let weak_for_focus_out = cx.entity().downgrade();

        let focus_in_address = window.on_focus_in(&address_focus, cx, {
            let view = weak_for_focus_in;
            move |_, cx| {
                let _ = view.update(cx, |this: &mut Self, cx| {
                    // Clicking, using the focus shortcut, or tabbing into the address bar while
                    // the page holds the native keyboard: take it back, or
                    // every keystroke keeps going to the page.
                    if this
                        .host
                        .as_ref()
                        .is_some_and(|host| host.native_focus_within())
                    {
                        this.reclaim_native_keyboard(cx);
                    }
                });
            }
        });
        let focus_out_surface = window.on_focus_out(focus_handle, cx, {
            let view = weak_for_focus_out;
            move |_, window, cx| {
                // GPUI focus left this surface for another control (the chat
                // composer, a find bar): that control owns the keyboard now,
                // so the page hands the native side back. Deactivating the
                // window also reports an empty focus path; keep the page's
                // focus through that.
                let focused_elsewhere = window.is_window_active() && window.focused(cx).is_some();
                let _ = view.update(cx, |this: &mut Self, cx| {
                    if focused_elsewhere
                        && this
                            .host
                            .as_ref()
                            .is_some_and(|host| host.native_focus_within())
                    {
                        this.reclaim_native_keyboard(cx);
                    }
                });
            }
        });
        [focus_in_address, focus_out_surface]
    }

    /// Whether this tab currently owns a live (or initializing) native webview
    /// host in memory.
    pub fn has_live_webview(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            self.host.is_some() || self.host_creating
        }
        #[cfg(not(target_os = "windows"))]
        {
            self.host.is_some()
        }
    }

    /// Whether this tab has a navigated URL whose native webview was suspended
    /// in the background and needs to be recreated when it becomes visible.
    pub fn needs_resume(&self) -> bool {
        self.navigation_requested
            && self.current_url.is_some()
            && !self.has_live_webview()
            && self.host_error.is_none()
    }

    /// Mark a suspended tab as having a deferred resume in flight. Returns
    /// `true` once per suspension so `sync_browser_webviews` schedules only one
    /// `window.defer` callback instead of creating a native webview inside
    /// `Launcher::render`.
    pub fn claim_deferred_resume(&mut self) -> bool {
        if !self.needs_resume() || self.resume_scheduled {
            return false;
        }
        self.resume_scheduled = true;
        true
    }

    /// Clear `resume_scheduled` if the tab became inactive before the deferred
    /// resume fired.
    pub fn cancel_deferred_resume(&mut self) {
        self.resume_scheduled = false;
    }

    /// Drop the native webview host to free WebKit / WebView2 memory while
    /// keeping the tab's URL, title, and address bar intact for later resume.
    ///
    /// Called from the frame-top `sync_browser_webviews` pass for inactive
    /// background tabs, so this intentionally avoids `cx.notify()` to prevent
    /// recursive root re-renders mid-frame.
    pub fn suspend_webview(&mut self, _cx: &mut Context<Self>) {
        self.resume_scheduled = false;
        if !self.has_live_webview() {
            return;
        }
        #[cfg(target_os = "macos")]
        if let Some(host) = &self.host {
            host.mark_suspended();
        }
        #[cfg(target_os = "windows")]
        if let Some(host) = self.host.clone() {
            if host.native_focus_within() {
                self.reclaim_native_keyboard(_cx);
            }
            host.set_visible(false);
        }
        self.host = None;
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            self.host_generation = self.host_generation.wrapping_add(1);
        }
        #[cfg(target_os = "macos")]
        {
            self.page_shown = false;
            self.page_focus_requested = false;
        }
        #[cfg(target_os = "windows")]
        {
            self.host_creating = false;
            self.pending_url = None;
            self.pending_focus = false;
            self.was_natively_focused = false;
            self.snapshot = None;
            self.snapshot_pending = false;
            self.snapshot_epoch += 1;
        }
        self.loading = false;
        self.can_go_back = false;
        self.can_go_forward = false;
    }

    /// Recreate the native webview for a previously suspended tab and reload
    /// its last committed URL. Runs outside `render()` via `window.defer`.
    pub fn resume_webview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.resume_scheduled = false;
        if !self.needs_resume() {
            return;
        }
        let Some(url) = self.current_url.clone() else {
            return;
        };
        self.ensure_webview(window, cx);
        self.load_url_in_host(url, false, false, true, cx);
    }

    fn ensure_webview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.has_live_webview() || self.host_error.is_some() {
            return;
        }
        self.build_webview(window, cx);
    }

    pub fn refresh_localized_text(&mut self, cx: &mut Context<Self>) {
        self.address.update(cx, |address, cx| {
            address.set_placeholder(tr!("input.search_or_enter_address"), cx)
        });
        cx.notify();
    }

    /// The label the right panel tab shows for this surface.
    pub fn tab_label(&self) -> Option<String> {
        if let Some(title) = self.page_title.as_deref().filter(|t| !t.trim().is_empty()) {
            return Some(title.to_owned());
        }
        self.current_url
            .as_deref()
            .map(|url| display_url(url).to_owned())
    }

    #[cfg(target_os = "macos")]
    fn build_webview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use wry::dpi::{LogicalPosition, LogicalSize};

        let generation = self.host_generation;
        let deferred = Deferred {
            executor: cx.foreground_executor().clone(),
            cx: cx.to_async(),
            view: cx.entity().downgrade(),
        };

        let on_page_load = deferred.clone();
        let on_title = deferred.clone();
        let on_new_window = deferred.clone();

        let on_host_navigation = deferred.clone();
        // GPUI owns the frame and the container's visibility once the view is
        // handed over, so wry builds it visible at an empty size.
        let built = wry::WebViewBuilder::new()
            .with_bounds(wry::Rect {
                position: LogicalPosition::new(0.0, 0.0).into(),
                size: LogicalSize::new(0.0, 0.0).into(),
            })
            .with_focused(false)
            .with_accept_first_mouse(true)
            .with_devtools(true)
            .with_user_agent(USER_AGENT)
            .with_navigation_handler(move |url| {
                if !is_host_navigation(&url) {
                    return true;
                }
                on_host_navigation.update(move |this, cx| {
                    if this.host_generation == generation {
                        cx.emit(HostNavigation(url));
                    }
                });
                false
            })
            .with_on_page_load_handler(move |event, url| {
                let event = match event {
                    wry::PageLoadEvent::Started => PageLoad::Started,
                    wry::PageLoadEvent::Finished => PageLoad::Finished,
                };
                on_page_load.update(move |this, cx| {
                    if this.host_generation == generation {
                        this.page_load_changed(event, url, cx);
                    }
                });
            })
            .with_document_title_changed_handler(move |title| {
                on_title.update(move |this, cx| {
                    if this.host_generation == generation {
                        this.title_changed(title, cx);
                    }
                });
            })
            .with_new_window_req_handler(move |url, _features| {
                // One surface, one page: pop-ups and `target="_blank"` links
                // navigate in place instead of spawning windows.
                on_new_window.update(move |this, cx| {
                    if this.host_generation == generation {
                        this.navigate_to_url(url, cx);
                    }
                });
                wry::NewWindowResponse::Deny
            })
            .with_download_started_handler(|url, destination| {
                let Some(target) = download_destination(&url, destination.clone()) else {
                    return false;
                };
                *destination = target;
                true
            })
            .with_download_completed_handler(|_url, path, success| {
                if success && let Some(path) = path {
                    reveal_in_finder(&path);
                }
            })
            .build_as_child(window)
            .map_err(anyhow::Error::from)
            .and_then(|webview| WebviewHost::new(webview, window, cx));

        match built {
            Ok(host) => self.host = Some(Rc::new(host)),
            Err(error) => {
                let message = error.to_string();
                let mut event = launcher_diagnostics::Event::new("browser.webview_create_failed");
                event.describe(&message);
                event.warn();
                self.host_error = Some(message);
                cx.notify();
            }
        }
    }

    /// WebView2 as a child window of GPUI's.
    ///
    /// Nothing exists synchronously here: `create` returns before the
    /// environment and the controller do, and the host lands a few frames
    /// later through `webview_ready`. No user agent is set — WebView2's default already
    /// identifies as desktop Edge, and overriding it only makes sites guess
    /// worse.
    #[cfg(target_os = "windows")]
    fn build_webview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let parent = window_hwnd(window);
        if parent == 0 {
            let message = "the window has no native handle".to_owned();
            let mut event = launcher_diagnostics::Event::new("browser.webview_create_failed");
            event.describe(&message);
            event.warn();
            self.host_error = Some(message);
            cx.notify();
            return;
        }
        self.host_creating = true;
        let generation = self.host_generation;
        let deferred = Deferred {
            executor: cx.foreground_executor().clone(),
            cx: cx.to_async(),
            view: cx.entity().downgrade(),
        };
        let on_page_load = deferred.clone();
        let on_url = deferred.clone();
        let on_title = deferred.clone();
        let on_new_window = deferred.clone();
        let on_focus = deferred.clone();
        let on_ready = deferred.clone();

        host::WebviewHost::create(
            parent,
            host::Callbacks {
                page_load: Box::new(move |event, url| {
                    on_page_load.update(move |this, cx| {
                        if this.host_generation == generation {
                            this.page_load_changed(event, url, cx);
                        }
                    });
                }),
                url_changed: Box::new(move |url| {
                    on_url.update(move |this, cx| {
                        if this.host_generation == generation {
                            this.source_changed(url, cx);
                        }
                    });
                }),
                title: Box::new(move |title| {
                    on_title.update(move |this, cx| {
                        if this.host_generation == generation {
                            this.title_changed(title, cx);
                        }
                    });
                }),
                open_url: Box::new(move |url| {
                    on_new_window.update(move |this, cx| {
                        if this.host_generation == generation {
                            this.navigate_to_url(url, cx);
                        }
                    });
                }),
                focus_changed: Box::new(move || {
                    on_focus.update(move |this, cx| {
                        if this.host_generation == generation {
                            cx.notify();
                        }
                    });
                }),
            },
            Box::new(move |outcome| {
                on_ready.update(move |this, cx| this.webview_ready(generation, outcome, cx));
            }),
        );
    }

    /// The controller finished being created — or failed to be.
    #[cfg(target_os = "windows")]
    fn webview_ready(
        &mut self,
        generation: u64,
        outcome: Result<Rc<WebviewHost>, String>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.host_generation {
            return;
        }
        self.host_creating = false;
        match outcome {
            Ok(host) => {
                self.host = Some(host);
                // A URL typed before the page existed waits here rather than
                // being dropped on the floor.
                if let Some(url) = self.pending_url.take() {
                    let focus = std::mem::take(&mut self.pending_focus);
                    self.load_url_in_host(url, focus, false, true, cx);
                }
            }
            Err(error) => {
                let mut event = launcher_diagnostics::Event::new("browser.webview_create_failed");
                event.describe(&error);
                event.warn();
                self.host_error = Some(error);
            }
        }
        cx.notify();
    }

    /// The page navigated within the same document, so only the URL moved.
    /// Unlike a page load this must not touch `loading` or the title.
    #[cfg(target_os = "windows")]
    fn source_changed(&mut self, url: String, cx: &mut Context<Self>) {
        if url.is_empty() || self.current_url.as_deref() == Some(url.as_str()) {
            return;
        }
        self.current_url = Some(url);
        self.refresh_navigation_state();
        self.echo_page_url(cx);
        cx.notify();
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    fn build_webview(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        self.host_error = Some(tr!("browser.unavailable_on_platform"));
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    fn page_load_changed(&mut self, event: PageLoad, url: String, cx: &mut Context<Self>) {
        match event {
            PageLoad::Started => {
                self.loading = true;
                // A fresh document invalidates the previous page's title; the
                // new one arrives via the title observer once known.
                self.page_title = None;
                // Committed navigation supersedes whatever was frozen.
                #[cfg(target_os = "windows")]
                {
                    self.snapshot = None;
                }
            }
            PageLoad::Finished => self.loading = false,
        }
        if !url.is_empty() {
            self.current_url = Some(url);
        }
        self.refresh_navigation_state();
        self.echo_page_url(cx);
        cx.notify();
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    fn title_changed(&mut self, title: String, cx: &mut Context<Self>) {
        let title = (!title.trim().is_empty()).then_some(title);
        if self.page_title != title {
            self.page_title = title;
            cx.notify();
        }
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    fn refresh_navigation_state(&mut self) {
        if let Some(host) = &self.host {
            self.can_go_back = host.webview.can_go_back().unwrap_or(false);
            self.can_go_forward = host.webview.can_go_forward().unwrap_or(false);
        }
    }

    /// Push the committed page URL into the address field unless the user is
    /// mid-edit there.
    fn echo_page_url(&mut self, cx: &mut Context<Self>) {
        if self.address_dirty {
            return;
        }
        let Some(url) = self.current_url.clone() else {
            return;
        };
        let shown = display_url(&url).to_owned();
        self.address.update(cx, |address, cx| {
            if address.content() != shown {
                address.set_content(shown, cx);
            }
        });
        self.address_dirty = false;
    }

    fn navigate_to_input(&mut self, raw: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = resolve_address(&raw) else {
            return;
        };
        let url = match target {
            AddressTarget::Url(url) => url,
            AddressTarget::Search(query) => search_url(&query),
        };
        if is_host_navigation(&url) {
            cx.emit(HostNavigation(url));
            return;
        }
        self.host_error = None;
        self.ensure_webview(window, cx);
        self.load_url_in_host(url, true, true, true, cx);
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    fn navigate_to_url(&mut self, url: String, cx: &mut Context<Self>) {
        self.load_url_in_host(url, true, true, true, cx);
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    fn load_url_in_host(
        &mut self,
        url: String,
        focus: bool,
        clear_address_dirty: bool,
        notify: bool,
        cx: &mut Context<Self>,
    ) {
        if is_host_navigation(&url) {
            cx.emit(HostNavigation(url));
            return;
        }
        let Some(host) = &self.host else {
            #[cfg(target_os = "windows")]
            if self.host_creating {
                self.pending_url = Some(url.clone());
                self.pending_focus = focus;
                self.navigation_requested = true;
                self.loading = true;
                self.current_url = Some(url);
                if clear_address_dirty {
                    self.address_dirty = false;
                }
                self.echo_page_url(cx);
                if notify {
                    cx.notify();
                }
            }
            return;
        };
        if let Err(error) = host.webview.load_url(&url) {
            let message = error.to_string();
            let mut event = launcher_diagnostics::Event::new("browser.load_url_failed");
            event.describe(&message);
            event.warn();
            self.loading = false;
            self.host_error = Some(message);
            if !self.navigation_requested {
                self.host = None;
            }
            if notify {
                cx.notify();
            }
            return;
        }
        self.host_error = None;
        self.navigation_requested = true;
        self.loading = true;
        self.current_url = Some(url);
        if clear_address_dirty {
            self.address_dirty = false;
        }
        self.echo_page_url(cx);
        if focus {
            self.focus_page(cx);
        }
        if notify {
            cx.notify();
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    fn load_url_in_host(
        &mut self,
        _url: String,
        _focus: bool,
        _clear_address_dirty: bool,
        _notify: bool,
        _cx: &mut Context<Self>,
    ) {
    }

    /// Hand the keyboard to the page.
    fn focus_page(&mut self, _cx: &mut Context<Self>) {
        // Focusing the `NativeView`'s handle makes the page first responder;
        // the next frame has the window to do it with.
        #[cfg(target_os = "macos")]
        if self.host.is_some() {
            self.page_focus_requested = true;
            _cx.notify();
        }
        // `MoveFocus` runs WebView2's focus callbacks synchronously and this
        // is reached from inside an entity update, so it takes the next
        // executor turn.
        #[cfg(target_os = "windows")]
        if let Some(host) = self.host.clone() {
            _cx.foreground_executor()
                .spawn(async move {
                    host.focus_page();
                })
                .detach();
        } else if self.host_creating {
            self.pending_focus = true;
        }
    }

    /// Where focus should land when this surface becomes active: the page if
    /// there is one, otherwise the address bar ready for typing.
    pub fn focus_default(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.navigation_requested {
            self.focus_page(cx);
            window.focus(&self.focus_handle, cx);
        } else {
            self.focus_address(window, cx);
        }
    }

    pub fn focus_address(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.address.update(cx, |address, cx| {
            address.select_all_text(cx);
        });
        window.focus(&self.address.read(cx).focus(), cx);
        #[cfg(target_os = "macos")]
        {
            self.page_focus_requested = false;
        }
        // GPUI focus alone is not enough on Windows: while the page holds
        // the keyboard, plain keystrokes never reach GPUI.
        #[cfg(target_os = "windows")]
        self.reclaim_native_keyboard(cx);
        cx.notify();
    }

    fn restore_address(&mut self, cx: &mut Context<Self>) {
        self.address_dirty = false;
        self.echo_page_url(cx);
        cx.notify();
    }

    /// Per-frame push from the app: whether this surface is the visible right
    /// panel tab, and whether a GPUI overlay is open above it. Deduplicated
    /// down to real native calls by the host.
    #[cfg(target_os = "macos")]
    pub fn sync_native_state(
        &mut self,
        surface_visible: bool,
        _occluded: bool,
        cx: &mut Context<Self>,
    ) {
        let shown = surface_visible
            && self.navigation_requested
            && self.host.as_ref().is_some_and(|host| !host.is_suspended());
        if self.page_shown != shown {
            self.page_shown = shown;
            cx.notify();
        }
    }

    /// Per-frame push from the app: whether this surface is the visible right
    /// panel tab, and whether a GPUI overlay is open above it. Deduplicated
    /// down to real native calls by the host.
    #[cfg(target_os = "windows")]
    pub fn sync_native_state(
        &mut self,
        surface_visible: bool,
        occluded: bool,
        cx: &mut Context<Self>,
    ) {
        let occlusion_started = occluded && !self.occluded;
        self.occluded = occluded;

        let Some(host) = self.host.clone() else {
            return;
        };
        let has_page = self.navigation_requested;

        if surface_visible && has_page && occlusion_started && !self.snapshot_pending {
            self.request_snapshot(&host, cx);
        }
        if !occluded && (self.snapshot.is_some() || self.snapshot_pending) {
            // The frame the overlay closes, the frozen pixels and any capture
            // still in flight are both stale; bumping the epoch makes a late
            // completion drop itself instead of resurfacing under the next
            // occlusion.
            self.snapshot = None;
            self.snapshot_pending = false;
            self.snapshot_epoch += 1;
        }

        // The live view stays up until its replacement pixels exist: hiding
        // is deferred to the frame the snapshot lands (identical pixels, so
        // the swap is invisible), rather than blanking for the frames the
        // capture takes. Until then the overlay's page-overlapping portion
        // simply appears a frame or two late. If the capture fails, the
        // completion clears the pending flag and this hides the view anyway —
        // a blank page area beats a menu nobody can see.
        let covered_by_snapshot = occluded && !self.snapshot_pending;
        let show = surface_visible && has_page && !covered_by_snapshot;
        // A hidden page that still owns the keyboard would keep eating it.
        if !show && host.native_focus_within() {
            self.reclaim_native_keyboard(cx);
        }
        host.set_visible(show);
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    pub fn sync_native_state(
        &mut self,
        _surface_visible: bool,
        _occluded: bool,
        _cx: &mut Context<Self>,
    ) {
    }

    /// Capture the page as PNG, decode it off the UI thread, and swap it in
    /// if the occlusion that asked for it is still the current one.
    #[cfg(target_os = "windows")]
    fn request_snapshot(&mut self, host: &WebviewHost, cx: &mut Context<Self>) {
        self.snapshot_pending = true;
        let epoch = self.snapshot_epoch;
        let (captured, png) = futures::channel::oneshot::channel();
        host.webview.capture_preview(Box::new(move |bytes| {
            let _ = captured.send(bytes);
        }));
        cx.spawn(async move |this, cx| {
            let image = match png.await.ok().flatten() {
                Some(bytes) => {
                    cx.background_executor()
                        .spawn(async move { snapshot_from_png(&bytes) })
                        .await
                }
                None => None,
            };
            this.update(cx, |this, cx| {
                if this.snapshot_epoch == epoch {
                    this.snapshot_pending = false;
                    if this.occluded {
                        this.snapshot = image;
                    }
                    // Always redraw: the next frame's sync is what actually
                    // hides the live view now that the capture settled.
                    cx.notify();
                }
            })
        })
        .detach();
    }

    /// Keep GPUI focus and WebView2's keyboard focus coherent. They are
    /// separate systems: clicks inside the page move only the native side,
    /// clicks on GPUI controls move only GPUI's. Both directions are
    /// edge-triggered so neither rule fights the other's steady state:
    ///
    /// - GPUI focus just moved to a real control while the page held the
    ///   native keyboard → the control wins; reclaim the keyboard or every
    ///   keystroke would keep going to the page.
    /// - The page just became natively focused with GPUI focus unchanged →
    ///   mirror GPUI onto this surface so Browser-scoped key bindings resolve.
    #[cfg(target_os = "windows")]
    fn reconcile_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let natively_focused = self
            .host
            .as_ref()
            .is_some_and(|host| host.native_focus_within());
        let window_focus = window.focused(cx);
        let native_became_focused = natively_focused && !self.was_natively_focused;
        let window_focus_changed = window_focus != self.last_window_focus;
        let focus_on_gpui_control = window_focus
            .as_ref()
            .is_some_and(|focus| *focus != self.focus_handle);

        if natively_focused && window_focus_changed && focus_on_gpui_control {
            self.reclaim_native_keyboard(cx);
        } else if native_became_focused && !window_focus_changed {
            if self.address.read(cx).focus().is_focused(window) {
                // A stale native edge must never rip GPUI focus out of the
                // address bar mid-typing — the keyboard comes back instead.
                self.reclaim_native_keyboard(cx);
            } else {
                window.focus(&self.focus_handle, cx);
            }
        }

        self.was_natively_focused = natively_focused;
        self.last_window_focus = window_focus;
    }

    /// Return the keyboard to GPUI's window — deferred, since `SetFocus`
    /// runs WebView2's focus callbacks, which may re-enter GPUI.
    #[cfg(target_os = "windows")]
    fn reclaim_native_keyboard(&mut self, cx: &mut Context<Self>) {
        if let Some(host) = self.host.clone() {
            cx.foreground_executor()
                .spawn(async move {
                    if host.native_focus_within() {
                        host.focus_parent();
                    }
                })
                .detach();
        }
    }

    #[cfg(target_os = "macos")]
    fn estimated_progress(&self) -> f64 {
        self.host
            .as_ref()
            .map(|host| unsafe { host.wk().estimatedProgress() })
            .unwrap_or(0.0)
    }

    #[cfg(not(target_os = "macos"))]
    fn estimated_progress(&self) -> f64 {
        0.0
    }

    fn go_back(&mut self, _cx: &mut Context<Self>) {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        if let Some(host) = &self.host {
            let _ = host.webview.go_back();
            self.refresh_navigation_state();
            _cx.notify();
        }
    }

    fn go_forward(&mut self, _cx: &mut Context<Self>) {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        if let Some(host) = &self.host {
            let _ = host.webview.go_forward();
            self.refresh_navigation_state();
            _cx.notify();
        }
    }

    fn reload(&mut self, _cx: &mut Context<Self>) {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        if let Some(host) = &self.host
            && self.navigation_requested
        {
            let _ = host.webview.reload();
            self.loading = true;
            _cx.notify();
        }
    }

    fn hard_reload(&mut self, _cx: &mut Context<Self>) {
        #[cfg(target_os = "macos")]
        if let Some(host) = &self.host
            && self.navigation_requested
        {
            unsafe { host.wk().reloadFromOrigin() };
            self.loading = true;
            _cx.notify();
        }
        // WebView2 exposes no cache-bypassing reload; the scripted form is the
        // closest equivalent the page itself can perform.
        #[cfg(target_os = "windows")]
        if let Some(host) = &self.host
            && self.navigation_requested
        {
            let _ = host.webview.evaluate_script("location.reload(true)");
            self.loading = true;
            _cx.notify();
        }
    }

    fn stop_loading(&mut self, _cx: &mut Context<Self>) {
        #[cfg(target_os = "macos")]
        if let Some(host) = &self.host {
            unsafe { host.wk().stopLoading() };
            self.loading = false;
            self.refresh_navigation_state();
            _cx.notify();
        }
        #[cfg(target_os = "windows")]
        if let Some(host) = &self.host {
            let _ = host.webview.stop();
            self.loading = false;
            self.refresh_navigation_state();
            _cx.notify();
        }
    }

    fn toggle_devtools(&mut self) {
        #[cfg(target_os = "macos")]
        if let Some(host) = &self.host {
            if host.webview.is_devtools_open() {
                host.webview.close_devtools();
            } else {
                host.webview.open_devtools();
            }
        }
        // WebView2's devtools are a separate top-level window that the user
        // closes; there is no API to ask whether it is open, let alone shut
        // it, so this opens and re-focuses instead of toggling.
        #[cfg(target_os = "windows")]
        if let Some(host) = &self.host {
            let _ = host.webview.open_devtools();
        }
    }

    fn open_external(&self, cx: &mut Context<Self>) {
        if let Some(url) = &self.current_url {
            if is_host_navigation(url) {
                cx.emit(HostNavigation(url.clone()));
            } else if crate::md::host::external(url) {
                cx.open_url(url);
            }
        }
    }

    /// Forward a standard editing selector to the webview. GPUI's window view
    /// claims key equivalents before AppKit's responder chain reaches the
    /// webview, so Browser-scoped bindings route the classics back natively.
    #[cfg(target_os = "macos")]
    fn perform_editing_selector(&self, selector: objc2::runtime::Sel) {
        use objc2::runtime::{AnyObject, NSObjectProtocol};

        if let Some(host) = &self.host {
            let view = host.ns_view();
            if !view.respondsToSelector(selector) {
                return;
            }
            let nil: *mut AnyObject = std::ptr::null_mut();
            let _: *mut AnyObject =
                unsafe { objc2::msg_send![view, performSelector: selector, withObject: nil] };
        }
    }

    /// Run a document editing command in the page.
    ///
    /// WebView2 handles the standard chords itself when the page holds the
    /// keyboard; this covers the case where Launcher's own Browser-scoped
    /// bindings claimed the keystroke first.
    #[cfg(target_os = "windows")]
    fn perform_editing_command(&self, command: &str) {
        if let Some(host) = &self.host {
            let _ = host
                .webview
                .evaluate_script(&format!("document.execCommand('{command}')"));
        }
    }

    fn webview_copy(&self) {
        #[cfg(target_os = "macos")]
        self.perform_editing_selector(objc2::sel!(copy:));
        #[cfg(target_os = "windows")]
        self.perform_editing_command("copy");
    }

    fn webview_cut(&self) {
        #[cfg(target_os = "macos")]
        self.perform_editing_selector(objc2::sel!(cut:));
        #[cfg(target_os = "windows")]
        self.perform_editing_command("cut");
    }

    fn webview_paste(&self) {
        #[cfg(target_os = "macos")]
        self.perform_editing_selector(objc2::sel!(paste:));
        #[cfg(target_os = "windows")]
        self.perform_editing_command("paste");
    }

    fn webview_select_all(&self) {
        #[cfg(target_os = "macos")]
        self.perform_editing_selector(objc2::sel!(selectAll:));
        #[cfg(target_os = "windows")]
        self.perform_editing_command("selectAll");
    }

    fn toolbar_button(
        &self,
        id: &'static str,
        icon_path: &'static str,
        enabled: bool,
        tooltip: String,
        theme: Theme,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> gpui_component::button::Button {
        use crate::ui::ActivationExt as _;
        use crate::ui::tokens;
        use gpui_component::Disableable as _;
        use gpui_component::button::{Button, ButtonVariants as _};

        let base = Button::new(id)
            .tooltip(tooltip)
            .ghost()
            .compact()
            .disabled(!enabled)
            .rounded(tokens::radius::sm())
            .size(tokens::size::toolbar_button())
            .p_0()
            .child(icon(
                icon_path,
                tokens::size::ICON_MD,
                if enabled {
                    theme.text_secondary
                } else {
                    theme.text_ghost
                },
            ));
        if !enabled {
            return base;
        }
        base.on_activation(cx, on_click)
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        let has_page = self.navigation_requested;
        let secure = self.current_url.as_deref().is_some_and(is_secure_url);

        div()
            .h(px(TOOLBAR_HEIGHT))
            .flex_none()
            .px(px(10.0))
            .flex()
            .items_center()
            .gap(px(2.0))
            .border_b_1()
            .border_color(theme.border)
            .child(
                gpui_component::toolbar::Toolbar::new("browser-navigation")
                    .p_0()
                    .min_h_0()
                    .gap(px(2.0))
                    .child(self.toolbar_button(
                        "browser-back",
                        "icons/arrow-left.svg",
                        self.can_go_back,
                        tr!(
                            "browser.back",
                            shortcut = crate::platform::primary_shortcut("⌘[", "Ctrl+[")
                        ),
                        theme,
                        |this, _, cx| this.go_back(cx),
                        cx,
                    ))
                    .child(self.toolbar_button(
                        "browser-forward",
                        "icons/arrow-right.svg",
                        self.can_go_forward,
                        tr!(
                            "browser.forward",
                            shortcut = crate::platform::primary_shortcut("⌘]", "Ctrl+]")
                        ),
                        theme,
                        |this, _, cx| this.go_forward(cx),
                        cx,
                    ))
                    .child(if self.loading {
                        self.toolbar_button(
                            "browser-stop",
                            "icons/x.svg",
                            true,
                            tr!("browser.stop_loading"),
                            theme,
                            |this, _, cx| this.stop_loading(cx),
                            cx,
                        )
                    } else {
                        self.toolbar_button(
                            "browser-reload",
                            "icons/rotate-cw.svg",
                            has_page,
                            tr!(
                                "browser.reload",
                                shortcut = crate::platform::primary_shortcut("⌘R", "Ctrl+R")
                            ),
                            theme,
                            |this, _, cx| this.reload(cx),
                            cx,
                        )
                    }),
            )
            .child(
                TextField::new("browser-address", self.address.clone())
                    .icon(
                        if secure {
                            "icons/lock.svg"
                        } else {
                            "icons/globe.svg"
                        },
                        11.0,
                    )
                    .key_context("BrowserAddress")
                    .on_action(cx.listener(|this, _: &crate::BrowserAddressCancel, _, cx| {
                        this.restore_address(cx);
                    }))
                    .min_w_0()
                    .flex_1()
                    .mx(px(4.0))
                    .relative()
                    .when(self.loading, |element| {
                        element.child(browser_load_progress(self.estimated_progress(), theme))
                    }),
            )
            .child(self.toolbar_button(
                "browser-open-external",
                "icons/external-link.svg",
                has_page,
                tr!("browser.open_external"),
                theme,
                |this, _, cx| this.open_external(cx),
                cx,
            ))
    }

    fn render_placeholder(
        &self,
        error: Option<SharedString>,
        theme: Theme,
    ) -> gpui_component::empty::Empty {
        use gpui_component::empty::{Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyTitle};
        let (glyph, title, message, width) = if let Some(error) = error {
            (
                icon("icons/alert.svg", 22.0, theme.text_tertiary),
                tr!("browser.unavailable"),
                error,
                340.0,
            )
        } else {
            (
                icon("icons/globe.svg", 24.0, theme.text_ghost),
                tr!("browser.browse_web"),
                tr!(
                    "browser.start_hint",
                    shortcut = crate::platform::primary_shortcut("⌘L", "Ctrl+L")
                )
                .into(),
                310.0,
            )
        };
        Empty::new()
            .min_h_0()
            .pt_0()
            .px(px(48.0))
            .pb(px(40.0))
            .header(
                EmptyHeader::new()
                    .gap(px(6.0))
                    .max_w(px(width))
                    .media(EmptyMedia::new().mb(px(8.0)).child(glyph))
                    .title(
                        EmptyTitle::new()
                            .text_size(crate::ui::tokens::font::body())
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child(title),
                    )
                    .description(
                        EmptyDescription::new()
                            .text_size(crate::ui::tokens::font::subhead())
                            .line_height(sp(17.0))
                            .text_color(theme.text_tertiary)
                            .child(message),
                    ),
            )
    }

    /// The page area. The native webview paints itself; GPUI paints what is
    /// underneath it — the surface colour shows only before the page's first
    /// frame, or on Windows while an overlay's snapshot is still being
    /// captured. The panel's resize handle keeps itself entirely left of this
    /// area, so the page owns the full width.
    fn render_page_area(&self, theme: Theme, _cx: &mut Context<Self>) -> Div {
        let radius = px(crate::ui::tokens::radius::concentric(
            crate::ui::tokens::radius::LG,
            1.0,
        ));
        let area = div()
            .flex_1()
            .min_h_0()
            .relative()
            .rounded_b(radius)
            .bg(theme.surface);

        // `NativeView` lays the page out, clips it, and composites it beneath
        // GPUI's own content; leaving it unpainted hides it.
        #[cfg(target_os = "macos")]
        let area = area.when_some(
            self.host.as_ref().filter(|_| self.page_shown),
            |area, host| {
                host.native.set_background(theme.surface, _cx);
                area.child(host.native.clone())
            },
        );

        #[cfg(target_os = "windows")]
        let area = {
            let host = self.host.clone();
            area.child(
                canvas(
                    move |bounds, window, _| {
                        if let Some(host) = &host {
                            host.sync_bounds(bounds, window.scale_factor());
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .when_some(
                self.occluded.then(|| self.snapshot.clone()).flatten(),
                |element, snapshot| {
                    element.child(
                        img(snapshot)
                            .absolute()
                            .size_full()
                            .rounded_b(radius)
                            .object_fit(ObjectFit::Fill),
                    )
                },
            )
        };

        area
    }
}

/// Distilled page-load event, so handler closures stay free of wry types.
#[derive(Clone, Copy)]
#[cfg(any(target_os = "macos", target_os = "windows"))]
enum PageLoad {
    Started,
    Finished,
}

/// Decode WebView2's PNG preview into pixels GPUI paints synchronously, in
/// the tightly packed BGRA order [`gpui::RenderImage`] uploads as-is.
#[cfg(any(target_os = "windows", test))]
fn snapshot_from_png(png: &[u8]) -> Option<std::sync::Arc<gpui::RenderImage>> {
    let mut pixels = image::load_from_memory_with_format(png, image::ImageFormat::Png)
        .ok()?
        .into_rgba8();
    for pixel in pixels.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    Some(std::sync::Arc::new(gpui::RenderImage::new(vec![
        image::Frame::new(pixels),
    ])))
}

#[cfg(target_os = "macos")]
fn download_destination(url: &str, suggested: std::path::PathBuf) -> Option<std::path::PathBuf> {
    let downloads = dirs::download_dir()?;
    let name = suggested
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .or_else(|| {
            url.split(['?', '#'])
                .next()?
                .rsplit('/')
                .next()
                .map(str::to_owned)
                .filter(|name| !name.is_empty())
        })
        .unwrap_or_else(|| "download".to_owned());

    let path = downloads.join(&name);
    if !path.exists() {
        return Some(path);
    }
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem.to_owned(), format!(".{extension}")),
        _ => (name, String::new()),
    };
    (2..1000)
        .map(|counter| downloads.join(format!("{stem} ({counter}){extension}")))
        .find(|candidate| !candidate.exists())
}

#[cfg(target_os = "macos")]
fn reveal_in_finder(path: &std::path::Path) {
    use objc2_app_kit::NSWorkspace;
    use objc2_foundation::{NSArray, NSString, NSURL};

    let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
    let urls = NSArray::from_retained_slice(&[url]);
    NSWorkspace::sharedWorkspace().activateFileViewerSelectingURLs(&urls);
}

impl Focusable for BrowserView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for BrowserView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current(cx);
        #[cfg(target_os = "windows")]
        self.reconcile_focus(window, cx);
        #[cfg(target_os = "macos")]
        if self.page_focus_requested
            && self.page_shown
            && let Some(host) = &self.host
        {
            self.page_focus_requested = false;
            window.focus(&host.native.focus_handle(cx), cx);
        }
        // Only WKWebView offers a changing progress estimate. Sample it on
        // the shared pulse instead of requesting a whole frame at display rate.
        // Load start and finish notify independently on both native platforms.
        #[cfg(target_os = "macos")]
        if self.loading && self.page_shown && window.is_window_active() && !cx.reduce_motion() {
            crate::ui::motion::pulse_lease(window.current_view(), cx);
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let _ = window;

        let body = if let Some(error) = self.host_error.clone() {
            self.render_placeholder(Some(error.into()), theme)
                .into_any_element()
        } else if self.navigation_requested {
            self.render_page_area(theme, cx).into_any_element()
        } else {
            self.render_placeholder(None, theme).into_any_element()
        };

        div()
            .id("browser-surface")
            .track_focus(&self.focus_handle)
            .key_context("Browser")
            .on_action(cx.listener(|this, _: &BrowserBack, _, cx| this.go_back(cx)))
            .on_action(cx.listener(|this, _: &BrowserForward, _, cx| this.go_forward(cx)))
            .on_action(cx.listener(|this, _: &BrowserReload, _, cx| this.reload(cx)))
            .on_action(cx.listener(|this, _: &BrowserHardReload, _, cx| this.hard_reload(cx)))
            .on_action(cx.listener(|this, _: &BrowserStop, _, cx| this.stop_loading(cx)))
            .on_action(cx.listener(|this, _: &BrowserDevtools, _, _| this.toggle_devtools()))
            .on_action(cx.listener(|this, _: &FocusBrowserAddress, window, cx| {
                this.focus_address(window, cx);
            }))
            .on_action(cx.listener(|this, _: &WebviewCopy, _, _| this.webview_copy()))
            .on_action(cx.listener(|this, _: &WebviewCut, _, _| this.webview_cut()))
            .on_action(cx.listener(|this, _: &WebviewPaste, _, _| this.webview_paste()))
            .on_action(cx.listener(|this, _: &WebviewSelectAll, _, _| this.webview_select_all()))
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .child(self.render_toolbar(cx))
            .child(body)
    }
}

/// The address input's context menu floats above the native webview's area,
/// so the app's occlusion sync needs to know when it is open.
impl BrowserView {
    pub fn overlay_open(&self, cx: &App) -> bool {
        self.address.read(cx).context_menu_open()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_resolve_like_an_omnibox() {
        assert_eq!(
            resolve_address("https://example.com"),
            Some(AddressTarget::Url("https://example.com".into()))
        );
        assert_eq!(
            resolve_address("localhost:3000"),
            Some(AddressTarget::Url("http://localhost:3000".into()))
        );
        assert_eq!(
            resolve_address("127.0.0.1:8080/api"),
            Some(AddressTarget::Url("http://127.0.0.1:8080/api".into()))
        );
        assert_eq!(
            resolve_address("example.com/docs?q=1"),
            Some(AddressTarget::Url("https://example.com/docs?q=1".into()))
        );
        assert_eq!(
            resolve_address("about:blank"),
            Some(AddressTarget::Url("about:blank".into()))
        );
        assert_eq!(
            resolve_address("rust borrow checker"),
            Some(AddressTarget::Search("rust borrow checker".into()))
        );
        assert_eq!(
            resolve_address("what is wry"),
            Some(AddressTarget::Search("what is wry".into()))
        );
        assert_eq!(
            resolve_address("readme"),
            Some(AddressTarget::Search("readme".into()))
        );
        assert_eq!(resolve_address("   "), None);
    }

    #[test]
    fn host_urls_are_intercepted_before_navigation() {
        for input in [
            "localhost:1234",
            "[::1]:3000",
            "dev.localhost:9000/app",
            "127.1:3010/x",
            "http://0.0.0.0:8000",
            "file:///workspace/example.rs",
        ] {
            let Some(AddressTarget::Url(url)) = resolve_address(input) else {
                panic!("Unexpected search for {input}");
            };
            assert!(is_host_navigation(&url), "{input}");
        }
        assert!(!is_host_navigation("https://localhost.example.com/a"));
        assert!(!is_host_navigation(
            "https://example.com/?url=localhost:1234"
        ));
    }

    #[test]
    fn search_urls_encode_queries() {
        assert_eq!(
            search_url("rust borrow checker"),
            "https://www.google.com/search?q=rust+borrow+checker"
        );
        assert_eq!(
            search_url("a&b=c"),
            "https://www.google.com/search?q=a%26b%3Dc"
        );
    }

    #[test]
    fn the_address_bar_hides_only_the_https_scheme() {
        assert_eq!(display_url("https://example.com/x"), "example.com/x");
        assert_eq!(
            display_url("http://localhost:3000"),
            "http://localhost:3000"
        );
        assert!(is_secure_url("https://example.com"));
        assert!(!is_secure_url("http://localhost:3000"));
    }

    #[test]
    fn png_snapshots_decode_to_bgra() {
        let mut png = Vec::new();
        image::RgbaImage::from_raw(2, 1, vec![255, 0, 0, 255, 0, 255, 0, 255])
            .unwrap()
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let snapshot = snapshot_from_png(&png).unwrap();
        assert_eq!(snapshot.size(0), gpui::size(2.into(), 1.into()));
        assert_eq!(
            snapshot.as_bytes(0).unwrap(),
            &[0, 0, 255, 255, 0, 255, 0, 255]
        );
        assert!(snapshot_from_png(b"not a png").is_none());
    }

    #[test]
    fn download_names_do_not_overwrite() {
        // Pure-logic check of the uniquing shape; the filesystem probe path is
        // exercised by using a directory that cannot collide.
        let unique =
            std::env::temp_dir().join(format!("launcher-download-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&unique).unwrap();
        std::fs::write(unique.join("file.txt"), "x").unwrap();
        let (stem, extension) = match "file.txt".rsplit_once('.') {
            Some((stem, extension)) if !stem.is_empty() => {
                (stem.to_owned(), format!(".{extension}"))
            }
            _ => ("file.txt".to_owned(), String::new()),
        };
        let next = (2..1000)
            .map(|counter| unique.join(format!("{stem} ({counter}){extension}")))
            .find(|candidate| !candidate.exists())
            .unwrap();
        assert_eq!(next.file_name().unwrap().to_str().unwrap(), "file (2).txt");
        std::fs::remove_dir_all(unique).unwrap();
    }

    #[gpui::test]
    fn empty_browser_exposes_named_navigation_without_creating_a_webview(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(gpui_component::init);
        let (view, cx) = cx.add_window_view(|window, cx| BrowserView::new(window, cx));
        cx.simulate_accessibility_activation();
        let tree = cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            window.debug_a11y_tree_json().unwrap()
        });
        let tree: serde_json::Value = serde_json::from_str(&tree).unwrap();
        let nodes = tree["nodes"].as_object().unwrap();
        let has_control = |name: String| {
            nodes
                .values()
                .any(|node| node["aria"]["role"] == "Button" && node["aria"]["label"] == name)
        };
        assert!(nodes.values().any(|node| node["aria"]["role"] == "Toolbar"));
        assert!(has_control(tr!(
            "browser.back",
            shortcut = crate::platform::primary_shortcut("⌘[", "Ctrl+[")
        )));
        assert!(has_control(tr!(
            "browser.forward",
            shortcut = crate::platform::primary_shortcut("⌘]", "Ctrl+]")
        )));
        assert!(has_control(tr!(
            "browser.reload",
            shortcut = crate::platform::primary_shortcut("⌘R", "Ctrl+R")
        )));
        view.read_with(cx, |browser, _| assert!(!browser.has_live_webview()));
    }

    #[gpui::test]
    fn browser_loading_samples_do_not_schedule_extra_frames(cx: &mut gpui::TestAppContext) {
        struct Loading(f64);
        impl Render for Loading {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                div()
                    .relative()
                    .w(px(200.))
                    .h(px(28.))
                    .child(browser_load_progress(self.0, Theme::current(cx)))
            }
        }
        cx.update(gpui_component::init);
        cx.update(|cx| cx.set_reduce_motion(false));
        let (view, cx) = cx.add_window_view(|_, _| Loading(0.));
        cx.simulate_accessibility_activation();
        for (sample, expected) in [(0., 4.), (0.375, 37.5), (0.93, 93.), (1., 100.)] {
            view.update(cx, |loading, cx| {
                loading.0 = sample;
                cx.notify();
            });
            cx.run_until_parked();
            cx.update(|window, cx| {
                assert_eq!(window.simulate_next_frame(cx), 0);
                let tree: serde_json::Value =
                    serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap();
                assert!(tree["nodes"].as_object().unwrap().values().any(|node| {
                    node["aria"]["role"] == "ProgressIndicator"
                        && node["aria"]["numeric_value"].as_f64() == Some(expected)
                }));
            });
        }
    }

    #[gpui::test]
    fn browser_tab_order_reaches_address_and_skips_disabled_controls(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(gpui_component::init);
        let (view, cx) = cx.add_window_view(|window, cx| BrowserView::new(window, cx));
        let address = view.read_with(cx, |browser, cx| browser.address.read(cx).focus());
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            window.focus_next(cx);
            assert!(address.is_focused(window));
        });

        // Exercise the navigation toolbar without starting a native webview.
        view.update(cx, |browser, cx| {
            browser.can_go_back = true;
            cx.notify();
        });
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            window.focus_prev(cx);
            assert!(!address.is_focused(window));
            window.focus_next(cx);
            assert!(address.is_focused(window));
        });
    }

    #[gpui::test]
    fn new_browser_tab_defers_native_webview_creation(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (view, cx) = cx.add_window_view(|window, cx| BrowserView::new(window, cx));
        view.read_with(cx, |browser, _| {
            assert!(!browser.has_live_webview());
            assert!(!browser.needs_resume());
            assert_eq!(browser.tab_label(), None);
        });
    }
}
