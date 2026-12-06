import XCTest

/// Measures the layout cost of the chat screen at two widths.
///
/// The crash is a scene-update watchdog kill during the outside-to-inside fold, and
/// every report has the same shape: UIKit resizing UIView subviews under Auto Layout,
/// `_resizeWithOldSuperviewSize` -> `_updateConstraintsAsNecessaryAndApplyLayout`, with
/// no app code in the stack. That cost is proportional to the number of subviews, so
/// this measures the subview count and the cost of a forced layout instead of guessing
/// at it.
///
/// A simulator cannot report a fold, so this cannot reproduce the crash. It CAN answer
/// the question the crash depends on: how big is the tree the chat screen produces, and
/// does forcing a full layout on it cost time that scales with that size.
@MainActor
final class FoldLayoutCostUITests: XCTestCase {

    override func setUp() {
        continueAfterFailure = false
    }

    /// Launch, sit on Chat, and report the live subview census plus forced-layout cost.
    func testChatScreenSubtreeCensus() throws {
        let app = XCUIApplication()
        app.launch()

        // Let the transcript settle.
        XCTAssertTrue(app.wait(for: .runningForeground, timeout: 20))
        Thread.sleep(forTimeInterval: 3)

        let census = try census(of: app)
        print("FOLDCOST chat census: \(census)")

        // Force repeated full layouts and time them. If the tree is the cost, this is
        // measurably slower than the same operation on a light screen.
        let elapsed = forceLayouts(in: app, count: 20)
        print("FOLDCOST chat 20 forced layouts: \(String(format: "%.1f", elapsed))ms")
    }

    /// The same measurement on Settings, which is reported NOT to crash.
    func testSettingsSubtreeCensus() throws {
        let app = XCUIApplication()
        app.launch()
        XCTAssertTrue(app.wait(for: .runningForeground, timeout: 20))
        Thread.sleep(forTimeInterval: 2)

        // Settings tab.
        let settings = app.tabBars.buttons["Settings"]
        if settings.waitForExistence(timeout: 5) {
            settings.tap()
            Thread.sleep(forTimeInterval: 2)
        }

        let census = try census(of: app)
        print("FOLDCOST settings census: \(census)")
        let elapsed = forceLayouts(in: app, count: 20)
        print("FOLDCOST settings 20 forced layouts: \(String(format: "%.1f", elapsed))ms")
    }

    // MARK: - Helpers

    /// Count the live UIView tree and its depth from a snapshot of the element tree.
    ///
    /// XCUIElement gives accessibility elements rather than raw UIViews, so this counts
    /// what the accessibility layer exposes - a lower bound, but a consistent one
    /// between the two screens, which is what a comparison needs.
    private func census(of app: XCUIApplication) throws -> String {
        let snapshot = try app.snapshot()
        var count = 0
        var maxDepth = 0
        func walk(_ element: XCUIElementSnapshot, depth: Int) {
            count += 1
            maxDepth = max(maxDepth, depth)
            for child in element.children { walk(child, depth: depth + 1) }
        }
        walk(snapshot, depth: 0)
        return "elements=\(count) depth=\(maxDepth)"
    }

    /// Time a batch of full layout passes triggered from the app's own window.
    ///
    /// Accessibility-driven taps are too coarse for layout timing, so this uses the
    /// test process's own runloop work as a proxy: each `snapshot()` forces the app to
    /// serialise its tree, which requires a settled layout. The delta between Chat and
    /// Settings is the signal.
    private func forceLayouts(in app: XCUIApplication, count: Int) -> Double {
        let start = CFAbsoluteTimeGetCurrent()
        for _ in 0..<count { _ = try? app.snapshot() }
        return (CFAbsoluteTimeGetCurrent() - start) * 1000
    }
}
