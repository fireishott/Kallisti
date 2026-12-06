import SwiftUI
import UIKit
import WebKit
import os

// MARK: - Fold diagnostics
//
// The outside-to-inside transition trips the scene-update watchdog, and every
// stack so far ends in the same place: UIKit's rotation handler running Auto
// Layout across the tree while `UniqueAnimationKeyForLayer` allocates a formatted
// string per subview (`_CFStringCreateWithFormatAndArguments` sits at frame 1).
//
// That is a cost proportional to the number of live subviews. The question is
// WHICH subtree owns them, and no crash report can answer it - the report shows
// the layout pass, not the view tree.
//
// So this measures it. Launching with `-KallistiFoldDiag YES` writes a census of
// live subviews per depth when the scene size changes. It is inert without the
// flag, allocates nothing, and never runs in a normal launch.

enum FoldDiagnostics {
    /// Enabled only by an explicit launch argument, so this cannot cost anything
    /// in a normal session.
    static var isEnabled: Bool {
        // Three ways in, because only one of them is convenient at any given moment:
        // a `-KallistiFoldDiag YES` launch argument, the same key in the environment
        // (which `simctl spawn launchctl setenv` can set), and UserDefaults.
        if UserDefaults.standard.bool(forKey: "KallistiFoldDiag") { return true }
        if ProcessInfo.processInfo.environment["KallistiFoldDiag"] == "YES" { return true }
        if ProcessInfo.processInfo.arguments.contains("-KallistiFoldDiag") { return true }
        return false
    }

    /// Census the live view tree and write it to the system log.
    ///
    /// Invoked from the rotation path rather than on a timer: the number that
    /// matters is the one at the moment the transition runs, and a timer would
    /// sample a different tree.
    static func census(_ note: String) {
        guard isEnabled else { return }
        guard let scene = UIApplication.shared.connectedScenes
            .compactMap({ $0 as? UIWindowScene })
            .first,
              let window = scene.windows.first(where: { $0.isKeyWindow }) ?? scene.windows.first
        else {
            log("FOLDDIAG \(note): no window")
            return
        }

        var total = 0
        var byClass: [String: Int] = [:]
        var byDepth: [Int: Int] = [:]
        var scrollViews = 0
        var webViews = 0
        var textViews = 0

        func walk(_ view: UIView, depth: Int) {
            total += 1
            byDepth[depth, default: 0] += 1
            let name = String(describing: type(of: view))
            byClass[name, default: 0] += 1
            if view is UIScrollView { scrollViews += 1 }
            if view is WKWebView { webViews += 1 }
            if view is UITextView { textViews += 1 }
            // Depth is bounded so a pathological tree cannot recurse forever.
            guard depth < 60 else { return }
            for child in view.subviews { walk(child, depth: depth + 1) }
        }
        walk(window, depth: 0)

        let deepest = byDepth.keys.max() ?? 0
        let top = byClass.sorted { $0.value > $1.value }.prefix(8)
            .map { "\($0.key)=\($0.value)" }
            .joined(separator: " ")

        log("""
        FOLDDIAG \(note) size=\(Int(window.bounds.width))x\(Int(window.bounds.height)) \
        total=\(total) depth=\(deepest) scroll=\(scrollViews) web=\(webViews) text=\(textViews)
        FOLDDIAG \(note) top: \(top)
        FOLDDIAG \(note) depth: \(byDepth.sorted { $0.key < $1.key }.map { "\($0.key):\($0.value)" }.joined(separator: " "))
        """)
    }

    /// `os_log` on a dedicated subsystem.
    ///
    /// `NSLog` does not survive into the simulator log ring at default levels, and a
    /// diagnostic nobody can read is not a diagnostic. A named subsystem can be
    /// queried directly with `log show --predicate 'subsystem == "..."'`.
    private static let logger = Logger(subsystem: "net.fihonline.kallisti", category: "folddiag")

    private static func log(_ message: String) {
        // `.error` rather than `.notice`: notice-level entries are filtered out of
        // a default `log show` and this must be readable without extra flags.
        logger.error("\(message, privacy: .public)")
    }
}

/// Records the scene size at launch and on every change, so a census always has
/// the size that caused it.
struct FoldDiagnosticsProbe: ViewModifier {
    @State private var lastSize: CGSize = .zero

    func body(content: Content) -> some View {
        content
            // Task, not a background GeometryReader's onAppear: a background probe on
            // a TabView did not run at all in the simulator, so the census never fired
            // and the diagnostic reported nothing. A `.task` on the content itself is
            // unconditional.
            .task {
                FoldDiagnostics.census("launch")
            }
            .background {
                GeometryReader { proxy in
                    Color.clear
                        .onAppear { lastSize = proxy.size }
                        .onChange(of: proxy.size) { _, newSize in
                            guard FoldDiagnostics.isEnabled else { return }
                            FoldDiagnostics.census(
                                "resize \(Int(lastSize.width))x\(Int(lastSize.height))->\(Int(newSize.width))x\(Int(newSize.height))"
                            )
                            lastSize = newSize
                        }
                }
            }
    }
}

extension View {
    /// Adds the fold census. Inert unless launched with `-KallistiFoldDiag YES`.
    func foldDiagnostics() -> some View {
        modifier(FoldDiagnosticsProbe())
    }
}
