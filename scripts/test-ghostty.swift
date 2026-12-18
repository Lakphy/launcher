// Run on macOS with `zsh scripts/build-ghostty.sh --test`. The window is
// never ordered on screen. No PTY, daemon, or system clipboard is involved.
import AppKit
@testable import GhosttyTerminal

private final class Events: @unchecked Sendable {
    private let lock = NSLock()
    private var kinds: Set<UInt8> = []
    private var input = Data()
    private var title = ""
    private var released = false

    func record(_ kind: UInt8, _ bytes: Data) {
        lock.withLock {
            kinds.insert(kind)
            if kind == 2 { input.append(bytes) }
            if kind == 3 { title = String(decoding: bytes, as: UTF8.self) }
            if kind == 5 { fatalError(String(decoding: bytes, as: UTF8.self)) }
        }
    }

    func saw(_ kind: UInt8) -> Bool { lock.withLock { kinds.contains(kind) } }
    var output: Data { lock.withLock { input } }
    var lastTitle: String { lock.withLock { title } }
    var isReleased: Bool { lock.withLock { released } }
    func finish() { lock.withLock { released = true } }
}

private func event(_ context: UnsafeRawPointer, _ kind: UInt8, _ ptr: UnsafePointer<UInt8>?,
                   _ count: Int, _ cols: UInt16, _ rows: UInt16) {
    if kind <= 1 { precondition(cols > 0 && rows > 0) }
    let events = Unmanaged<Events>.fromOpaque(context).takeUnretainedValue()
    events.record(kind, ptr.map { Data(bytes: $0, count: count) } ?? Data())
}

private func release(_ context: UnsafeRawPointer) {
    Unmanaged<Events>.fromOpaque(context).takeRetainedValue().finish()
}

@MainActor private func awaitEvent(_ description: String, _ check: () -> Bool) {
    let end = Date(timeIntervalSinceNow: 5)
    while !check() {
        precondition(Date() < end, "Timed out waiting for \(description)")
        RunLoop.main.run(until: Date(timeIntervalSinceNow: 0.01))
    }
}

// A long burst of output may require the main actor to service the Ghostty
// mailbox before it can drain. Exercise the same background path as Rust.
@MainActor private func feed(_ writer: UnsafeMutableRawPointer, _ text: String) {
    let address = UInt(bitPattern: writer)
    let group = DispatchGroup()
    DispatchQueue.global().async(group: group) {
        let sink = UnsafeMutableRawPointer(bitPattern: address)!
        Array(text.utf8).withUnsafeBufferPointer { hostReceive(sink, $0.baseAddress!, $0.count) }
        hostDrain(sink)
    }
    awaitEvent("drain") { group.wait(timeout: .now()) == .success }
}

@MainActor private func view(_ host: UnsafeMutableRawPointer) -> AppTerminalView {
    Unmanaged<AppTerminalView>.fromOpaque(hostView(host)).takeUnretainedValue()
}

@MainActor private func text(_ host: UnsafeMutableRawPointer) -> String {
    guard case let .inMemory(session) = view(host).configuration.backend else { fatalError() }
    return session.readViewportText() ?? ""
}

// No OS clipboard or visible alert is needed to test the denial paths.
@MainActor private func assertDenied(_ kind: TerminalClipboardRequestKind, _ view: AppTerminalView) {
    var answers: [Bool] = []
    let request = TerminalClipboardConfirmationRequest(contents: "sample", kind: kind) { answers.append($0) }
    let delegate = view.delegate as? any TerminalSurfaceClipboardConfirmationDelegate
    delegate?.terminalDidRequestClipboardConfirmation(request)
    precondition(answers == [false])
}

@MainActor private func exercise(_ a: Events, _ b: Events) {
    _ = NSApplication.shared.setActivationPolicy(.prohibited)
    precondition(GhosttyRuntimeResources.directoryURL != nil)
    precondition(GhosttyRuntimeResources.terminfoDirectoryURL != nil)
    let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 890, height: 660),
                          styleMask: .borderless, backing: .buffered, defer: true)
    let parent = Unmanaged.passUnretained(window.contentView!).toOpaque()
    let ha = makeHost(parent, Unmanaged.passRetained(a).toOpaque(), event, release, true, 13)
    let hb = makeHost(parent, Unmanaged.passRetained(b).toOpaque(), event, release, false, 13)
    hostResize(ha, 2, 2, 360, 360)
    hostResize(hb, 370, 2, 365, 375)
    awaitEvent("independent surfaces") { a.saw(0) && b.saw(0) }
    let wa = makeWriter(ha), wb = makeWriter(hb)
    feed(wa, "你好 A\u{1b}[6n")
    feed(wb, "Hello B\u{1b}[6n")
    awaitEvent("cursor position replies") {
        a.output == Data("\u{1b}[1;7R".utf8) && b.output == Data("\u{1b}[1;8R".utf8)
    }
    precondition(text(ha).contains("你好 A") && !text(ha).contains("Hello B"))
    precondition(text(hb).contains("Hello B") && !text(hb).contains("你好 A"))
    let v = view(ha)
    precondition(v.controller !== view(hb).controller)
    assertDenied(.paste, v)
    hostVisible(ha, true)
    assertDenied(.osc52Read, v)
    assertDenied(.osc52Write, v)
    hostFocus(ha, true)
    awaitEvent("focus") { window.firstResponder === v && a.saw(4) }
    precondition(!window.isVisible && v.layer?.cornerRadius == 13)
    for (code, chars, expected) in [(123, "\u{f702}", 1), (124, "\u{f703}", 5), (51, "\u{7f}", 21)] {
        let key = NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: [.command],
                                  timestamp: 1, windowNumber: 0, context: nil, characters: chars,
                                  charactersIgnoringModifiers: chars, isARepeat: false, keyCode: UInt16(code))!
        let target = a.output + Data([UInt8(expected)])
        v.keyDown(with: key)
        awaitEvent("shortcut \(code)") { a.output == target }
    }
    hostEdit(ha, 2) // Select all
    hostEdit(ha, 3) // Clear screen
    hostEdit(ha, 4) // Zoom in
    hostEdit(ha, 5) // Zoom out
    hostEdit(ha, 6) // Reset zoom
    hostCorners(ha, 1) // Top-left only
    precondition(v.layer?.maskedCorners == [.layerMinXMaxYCorner])
    hostCorners(ha, 0) // Square
    precondition(v.layer?.cornerRadius == 0)
    hostCorners(ha, 3) // Both top corners
    precondition(v.layer?.cornerRadius == 13)
    hostDark(ha, false)
    awaitEvent("theme") { v.controller?.effectiveColorScheme == .light }
    hostVisible(ha, false)
    awaitEvent("blur") { window.firstResponder !== v }
    hostResize(hb, 362, 3, 499, 495)
    awaitEvent("resize") { b.saw(1) }
    feed(wb, (0..<2500).map { "\u{1b}]2;Title\($0)\u{7}hi\r\n" }.joined())
    awaitEvent("hidden tab title") { b.lastTitle == "Title2499" }
    dropHost(ha)
    feed(wa, "post-detach")
    dropWriter(wa)
    feed(wb, "live after A")
    precondition(text(hb).contains("live after A"))
    dropWriter(wb)
    dropHost(hb)
    precondition(!window.isVisible)
}

private let a = Events(), b = Events()
autoreleasepool { exercise(a, b) }
awaitEvent("teardown") { a.isReleased && b.isReleased }
print("Ghostty bridge lifecycle passed")
