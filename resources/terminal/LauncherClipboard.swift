import Foundation

// SwiftPM normally generates this fallback. Both Launcher and CocoaPods put
// the _GhosttyTerminal.bundle resources in the signed app's resource directory.
extension Bundle {
    static var module: Bundle { .main }
}

#if canImport(UIKit)
import UIKit
#else
import AppKit
#endif

// Only a user paste can open a confirmation dialog. Terminal output, including
// a replay from a remote daemon, never gets permission to use the clipboard.
@MainActor
public extension TerminalClipboardConfirmationRequest {
    func confirmPaste(in view: TerminalView) {
        guard case .paste = kind, let window = view.window, !view.isHidden else {
            respond(allow: false)
            return
        }
        let strings = Bundle.ghosttyTerminal
        let title = strings.localizedString(forKey: "Paste into terminal?", value: nil, table: "LauncherTerminal")
        let warning = strings.localizedString(
            forKey: "This text may run commands immediately.", value: nil, table: "LauncherTerminal"
        )
        let paste = strings.localizedString(forKey: "Paste", value: nil, table: nil)
        let cancel = strings.localizedString(forKey: "Cancel", value: nil, table: "LauncherTerminal")
        #if canImport(UIKit)
        guard var presenter = window.rootViewController else {
            respond(allow: false)
            return
        }
        while let presented = presenter.presentedViewController { presenter = presented }
        guard view.isDescendant(of: presenter.view), !presenter.isBeingDismissed else {
            respond(allow: false)
            return
        }
        let alert = UIAlertController(title: title, message: warning, preferredStyle: .alert)
        let cancelAction = UIAlertAction(title: cancel, style: .cancel) { _ in self.respond(allow: false) }
        alert.addAction(cancelAction)
        alert.preferredAction = cancelAction
        alert.addAction(UIAlertAction(title: paste, style: .destructive) { [weak view, weak window] _ in
            self.respond(allow: window != nil && view?.window === window && view?.isHidden == false)
        })
        presenter.present(alert, animated: !UIAccessibility.isReduceMotionEnabled)
        #else
        guard window.attachedSheet == nil, !view.isHiddenOrHasHiddenAncestor else {
            respond(allow: false)
            return
        }
        let alert = NSAlert()
        alert.alertStyle = .warning
        alert.messageText = title
        alert.informativeText = warning
        alert.addButton(withTitle: cancel)
        alert.addButton(withTitle: paste)
        alert.beginSheetModal(for: window) { [weak view, weak window] response in
            self.respond(allow: response == .alertSecondButtonReturn && window != nil &&
                         view?.window === window && view?.isHiddenOrHasHiddenAncestor == false)
        }
        #endif
    }
}
