// Compiled alongside GhosttyTerminal. Rust owns the PTY transport. Only
// InMemoryTerminalSession may cross to the background transport worker.
import AppKit
import GhosttyKit

public typealias LauncherEvent = @convention(c) (
    UnsafeRawPointer, UInt8, UnsafePointer<UInt8>?, Int, UInt16, UInt16
) -> Void
public typealias LauncherRelease = @convention(c) (UnsafeRawPointer) -> Void

// A retained Rust weak reference. The session can outlive the NSView while
// queued output finishes. No callback borrows the view or re-enters GPUI.
private final class Callbacks: @unchecked Sendable {
    let context: UnsafeRawPointer
    let event: LauncherEvent
    let release: LauncherRelease

    init(_ context: UnsafeRawPointer, _ event: @escaping LauncherEvent, _ release: @escaping LauncherRelease) {
        self.context = context
        self.event = event
        self.release = release
    }

    deinit { release(context) }

    // Discriminants are shared with src/terminal/ghostty.rs.
    enum Kind: UInt8 { case ready, resize, input, title, focus, error, openURL }

    func send(_ kind: Kind, _ data: Data = Data(), _ a: UInt16 = 0, _ b: UInt16 = 0) {
        data.withUnsafeBytes { raw in
            event(context, kind.rawValue, raw.bindMemory(to: UInt8.self).baseAddress, raw.count, a, b)
        }
    }
}

@MainActor private final class LauncherTerminalView: AppTerminalView {
    // Ghostty swaps the initial CAMetalLayer for an IOSurfaceLayer when
    // the first drawable is created. Each replacement needs its own clip.
    var cornerRadius: CGFloat = 0 { didSet { clipLayer() } }
    // Bit 0 = top-left, Bit 1 = top-right (AppKit unflipped MaxY = top).
    var topCornerMask: UInt8 = 3 { didSet { clipLayer() } }
    private var pinchAccumulated: CGFloat = 0
    override var layer: CALayer? { didSet { clipLayer() } }

    private func clipLayer() {
        var corners: CACornerMask = []
        if topCornerMask & 1 != 0 { corners.insert(.layerMinXMaxYCorner) }
        if topCornerMask & 2 != 0 { corners.insert(.layerMaxXMaxYCorner) }
        if cornerRadius > 0 && !corners.isEmpty {
            layer?.cornerRadius = cornerRadius
            layer?.masksToBounds = true
            layer?.maskedCorners = corners
        } else {
            layer?.cornerRadius = 0
            layer?.masksToBounds = false
            layer?.maskedCorners = []
        }
    }

    override func magnify(with event: NSEvent) {
        if event.phase == .began {
            pinchAccumulated = 0
        }
        pinchAccumulated += event.magnification
        let threshold: CGFloat = 0.08
        while pinchAccumulated >= threshold {
            _ = performBindingAction("increase_font_size:1")
            pinchAccumulated -= threshold
        }
        while pinchAccumulated <= -threshold {
            _ = performBindingAction("decrease_font_size:1")
            pinchAccumulated += threshold
        }
        if event.phase == .ended || event.phase == .cancelled {
            pinchAccumulated = 0
        }
    }

    var capturingMouse: Bool {
        guard let raw = surface?.rawValue else { return false }
        return ghostty_surface_mouse_captured(raw)
    }

    override func rightMouseDown(with event: NSEvent) {
        if capturingMouse {
            super.rightMouseDown(with: event)
        } else {
            window?.makeFirstResponder(self)
            NSMenu.popUpContextMenu(selectionContextMenu(), with: event, for: self)
        }
    }

    override func rightMouseUp(with event: NSEvent) {
        if capturingMouse { super.rightMouseUp(with: event) }
    }

    @IBAction func clearScreen(_: Any?) {
        _ = performBindingAction("clear_screen")
    }

    override func selectionContextMenu() -> NSMenu {
        let menu = NSMenu()
        for (title, action, key) in [
            ("Copy", #selector(copy(_:)), "c"),
            ("Paste", #selector(paste(_:)), "v"),
            ("Select All", #selector(selectAll(_:)), "a"),
        ] {
            let label = Bundle(for: NSApplication.self).localizedString(forKey: title, value: title, table: nil)
            let item = NSMenuItem(title: label, action: action, keyEquivalent: key)
            item.target = self
            menu.addItem(item)
        }
        menu.addItem(.separator())
        let clearLabel = Bundle(for: NSApplication.self).localizedString(forKey: "Clear", value: "Clear", table: nil)
        let clearItem = NSMenuItem(title: clearLabel, action: #selector(clearScreen(_:)), keyEquivalent: "k")
        clearItem.target = self
        menu.addItem(clearItem)
        return menu
    }
}

@MainActor private final class Host: TerminalSurfaceTitleDelegate, TerminalSurfaceResizeDelegate,
    TerminalSurfaceFocusDelegate, TerminalSurfaceOpenURLDelegate {
    let view = LauncherTerminalView(frame: .zero)
    let session: InMemoryTerminalSession
    let callbacks: Callbacks
    var ready = false
    private var pendingTitle: String?

    init(_ parent: NSView, _ callbacks: Callbacks, dark: Bool, radius: CGFloat) {
        self.callbacks = callbacks
        // The resize delegate fires *after* the raw surface has been registered.
        // The earlier C backend resize callback can arrive during construction.
        session = InMemoryTerminalSession(write: { callbacks.send(.input, $0) }, resize: { _ in })
        view.isHidden = true
        view.setSurfaceVisible(false)
        view.appearance = NSAppearance(named: dark ? .darkAqua : .aqua)
        view.delegate = self
        view.configuration = TerminalSurfaceOptions(backend: .inMemory(session), fontSize: 12.5)
        // Each tab needs its own wakeup callback and configuration.
        let base = TerminalConfiguration { config in
            config.withFontFamily("Google Sans Code")
            config.withWindowPaddingX(10)
            config.withWindowPaddingY(8)
            config.withCursorStyleBlink(!NSWorkspace.shared.accessibilityDisplayShouldReduceMotion)
            // Keep Launcher in charge of app-wide shortcuts while preserving
            // native macOS Ghostty line/word editing, scrolling, and prompt navigation.
            config.withCustom("macos-option-as-alt", "true")
            for binding in [
                "clear", "super+c=copy_to_clipboard", "super+v=paste_from_clipboard",
                "super+a=select_all", "super+k=clear_screen",
                "super+left=text:\\x01", "super+right=text:\\x05",
                "super+backspace=text:\\x15",
                "alt+left=esc:b", "alt+right=esc:f",
                "alt+backspace=text:\\x1b\\x7f",
                "super+up=scroll_to_top", "super+down=scroll_to_bottom",
                "super+home=scroll_to_top", "super+end=scroll_to_bottom",
                "super+page_up=scroll_page_up", "super+page_down=scroll_page_down",
                "shift+page_up=scroll_page_up", "shift+page_down=scroll_page_down",
                "super+shift+up=jump_to_prompt:-1", "super+shift+down=jump_to_prompt:1",
            ] {
                config.withCustom("keybind", binding)
            }
            config.withCustom("copy-on-select", "false")
            // A remote program or a historical transcript must never read or
            // overwrite the Mac clipboard. Explicit copy and paste still work.
            config.withCustom("clipboard-read", "deny")
            config.withCustom("clipboard-write", "deny")
        }
        let theme = TerminalTheme(
            light: TerminalConfiguration.alabaster.background("FFFFFF").foreground("1F1F1F"),
            dark: TerminalConfiguration.afterglow.background("141416").foreground("E6E7EA")
        )
        let controller = TerminalController(configuration: base, theme: theme)
        controller.setColorScheme(dark ? .dark : .light)
        if let issue = controller.lastConfigurationIssue {
            callbacks.send(.error, Data(issue.utf8))
            return
        }
        view.controller = controller
        view.cornerRadius = radius
        if let overlay = parent.subviews.first(where: { NSStringFromClass(type(of: $0)) == "GPUIOverlayView" }) {
            parent.addSubview(view, positioned: .below, relativeTo: overlay)
        } else {
            parent.addSubview(view)
        }
    }

    func terminalDidResize(columns: Int, rows: Int) {
        guard columns > 0, rows > 0 else { return }
        // The wrapper normally suspends the entire app tick when hidden.
        // A background PTY can then fill the surface mailbox (e.g. OSC 2)
        // and block teardown. Keep servicing messages, while the coordinator's
        // visibility check and Ghostty's occlusion flag still stop drawing.
        if !ready { view.controller?.shouldProcessWakeup = nil }
        callbacks.send(ready ? .resize : .ready, Data(), UInt16(clamping: columns), UInt16(clamping: rows))
        ready = true
    }

    func terminalDidChangeTitle(_ title: String) {
        let scheduled = pendingTitle != nil
        pendingTitle = title
        guard !scheduled else { return }
        DispatchQueue.main.async { [weak self] in
            guard let self, let title = self.pendingTitle else { return }
            self.pendingTitle = nil
            self.callbacks.send(.title, Data(title.prefix(160).utf8))
        }
    }
    func terminalDidChangeFocus(_ focused: Bool) { callbacks.send(.focus, Data(), focused ? 1 : 0) }
    func terminalDidRequestOpenURL(_ url: String, kind: TerminalOpenURLKind) {
        callbacks.send(.openURL, Data(url.utf8))
    }

    func resize(_ frame: NSRect) {
        guard let parent = view.superview else { return }
        var rect = frame
        if !parent.isFlipped { rect.origin.y = parent.bounds.height - frame.maxY }
        view.frame = rect
        if !ready && view.window != nil && !rect.isEmpty {
            view.fitToSize()
            if view.surface == nil {
                let problem = view.controller?.lastConfigurationIssue ?? "Ghostty surface initialization failed"
                callbacks.send(.error, Data(problem.utf8))
            }
        }
    }

    func focus(_ enabled: Bool) {
        // Changing first responder can synchronously re-enter GPUI. Apply
        // the change after GPUI's frame/update and ignore detached views.
        DispatchQueue.main.async { [weak view] in
            guard let view, let window = view.window else { return }
            if enabled && !view.isHidden {
                window.makeFirstResponder(view)
            } else if window.firstResponder === view {
                window.makeFirstResponder(view.superview)
            }
        }
    }

    func show(_ visible: Bool) {
        if !visible { focus(false) }
        view.isHidden = !visible
        view.setSurfaceVisible(visible)
    }
}

@MainActor private func host(_ handle: UnsafeMutableRawPointer) -> Host {
    Unmanaged<Host>.fromOpaque(handle).takeUnretainedValue()
}

@_cdecl("launcher_ghostty_new")
@MainActor public func makeHost(
    _ rawParent: UnsafeMutableRawPointer, _ context: UnsafeRawPointer,
    _ event: @escaping LauncherEvent, _ release: @escaping LauncherRelease,
    _ dark: Bool, _ radius: Double
) -> UnsafeMutableRawPointer {
    let parent = Unmanaged<NSView>.fromOpaque(rawParent).takeUnretainedValue()
    let value = Host(parent, Callbacks(context, event, release), dark: dark, radius: radius)
    return Unmanaged.passRetained(value).toOpaque()
}

@_cdecl("launcher_ghostty_view")
@MainActor public func hostView(_ handle: UnsafeMutableRawPointer) -> UnsafeMutableRawPointer {
    Unmanaged.passUnretained(host(handle).view).toOpaque()
}

@_cdecl("launcher_ghostty_resize")
@MainActor public func hostResize(_ handle: UnsafeMutableRawPointer, _ x: Double, _ y: Double, _ w: Double, _ h: Double) {
    let value = host(handle)
    let frame = NSRect(x: x, y: y, width: w, height: h)
    if value.ready {
        value.resize(frame)
    } else {
        // The first non-empty size creates a Metal surface. Let the canvas
        // finish measuring and painting before Ghostty allocates it.
        DispatchQueue.main.async { [weak value] in value?.resize(frame) }
    }
}

@_cdecl("launcher_ghostty_edit")
@MainActor public func hostEdit(_ handle: UnsafeMutableRawPointer, _ action: UInt8) {
    let view = host(handle).view
    guard !view.isHidden else { return }
    switch action {
    case 0: view.copy(nil)
    case 1: view.paste(nil)
    case 2: view.selectAll(nil)
    case 3: _ = view.performBindingAction("clear_screen")
    case 4: _ = view.performBindingAction("increase_font_size:1")
    case 5: _ = view.performBindingAction("decrease_font_size:1")
    case 6: _ = view.performBindingAction("reset_font_size")
    default: break
    }
}

@_cdecl("launcher_ghostty_focus")
@MainActor public func hostFocus(_ handle: UnsafeMutableRawPointer, _ focus: Bool) {
    host(handle).focus(focus)
}

@_cdecl("launcher_ghostty_visible")
@MainActor public func hostVisible(_ handle: UnsafeMutableRawPointer, _ visible: Bool) {
    host(handle).show(visible)
}

@_cdecl("launcher_ghostty_dark")
@MainActor public func hostDark(_ handle: UnsafeMutableRawPointer, _ dark: Bool) {
    // Reconfiguring Ghostty can load a generated config file. Keep this
    // outside GPUI's render pass, and skip a tab that closed in the meantime.
    let view = host(handle).view
    DispatchQueue.main.async { [weak view] in
        view?.appearance = NSAppearance(named: dark ? .darkAqua : .aqua)
    }
}

@_cdecl("launcher_ghostty_corners")
@MainActor public func hostCorners(_ handle: UnsafeMutableRawPointer, _ mask: UInt8) {
    host(handle).view.topCornerMask = mask
}

@_cdecl("launcher_ghostty_free")
@MainActor public func dropHost(_ handle: UnsafeMutableRawPointer) {
    let value = Unmanaged<Host>.fromOpaque(handle).takeRetainedValue()
    value.show(false)
    value.view.delegate = nil
    value.view.removeFromSuperview()
    // Clearing a session waits for in-flight C calls. A parser stalled on
    // a full mailbox needs the main actor to tick before it can finish.
    let session = value.session
    DispatchQueue.global(qos: .userInitiated).async {
        session.waitForPendingOutput()
        DispatchQueue.main.async { value.view.controller = nil }
    }
}

// Retain just the thread-safe session, never an AppKit object. A concurrent
// detach invalidates pending writes using the session's surface generation.
@_cdecl("launcher_ghostty_writer")
@MainActor public func makeWriter(_ handle: UnsafeMutableRawPointer) -> UnsafeMutableRawPointer {
    Unmanaged.passRetained(host(handle).session).toOpaque()
}

private func writer(_ handle: UnsafeMutableRawPointer) -> InMemoryTerminalSession {
    Unmanaged<InMemoryTerminalSession>.fromOpaque(handle).takeUnretainedValue()
}

@_cdecl("launcher_ghostty_receive")
public func hostReceive(_ handle: UnsafeMutableRawPointer, _ data: UnsafePointer<UInt8>, _ count: Int) {
    writer(handle).receive(Data(bytes: data, count: count))
}

@_cdecl("launcher_ghostty_drain")
public func hostDrain(_ handle: UnsafeMutableRawPointer) {
    writer(handle).waitForPendingOutput()
}

@_cdecl("launcher_ghostty_writer_free")
public func dropWriter(_ handle: UnsafeMutableRawPointer) {
    Unmanaged<InMemoryTerminalSession>.fromOpaque(handle).release()
}
