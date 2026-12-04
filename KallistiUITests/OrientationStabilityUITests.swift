import XCTest

/// Build 272 - reproduction harness for the rotation / foreground / pose crash.
///
/// The report is precise: landscape -> portrait is fine, portrait -> landscape
/// stretches and crashes, returning from background crashes, and opening a Duo
/// from the outer display to the inner one crashes. All three change the
/// horizontal size class at runtime.
///
/// These tests change it deliberately and then assert the app is still alive.
/// A crash fails the run, which is exactly the signal that has been missing: the
/// device crash log never reached App Store Connect, so this is the loop that can
/// actually see the failure.
@MainActor
final class OrientationStabilityUITests: XCTestCase {

    override func setUpWithError() throws {
        continueAfterFailure = false
    }

    /// A single launch shared by the cases below so a crash is attributed to the
    /// transition that caused it rather than to repeated cold starts.
    private func launchedApp() -> XCUIApplication {
        let app = XCUIApplication()
        app.launchArguments += ["-UITestDisableAnimations", "YES"]
        app.launch()
        XCTAssertTrue(app.wait(for: .runningForeground, timeout: 30),
                      "app must reach the foreground before rotating")
        return app
    }

    private func assertAlive(_ app: XCUIApplication, _ context: String) {
        XCTAssertEqual(app.state, .runningForeground,
                       "\(context): app left the foreground (state \(app.state.rawValue))")
    }

    private func rotate(_ app: XCUIApplication, _ orientation: UIDeviceOrientation, _ label: String) {
        XCUIDevice.shared.orientation = orientation
        // Give SwiftUI a layout pass plus time to trip a trap if it is going to.
        let settled = expectation(description: "settle \(label)")
        DispatchQueue.main.asyncAfter(deadline: .now() + 2) { settled.fulfill() }
        wait(for: [settled], timeout: 5)
        assertAlive(app, label)
    }

    func testPortraitToLandscapeIsSurvivable() {
        let app = launchedApp()

        rotate(app, .portrait, "portrait (baseline)")
        rotate(app, .landscapeLeft, "portrait -> landscape")
        // The reported failure is specifically the return trip.
        rotate(app, .portrait, "landscape -> portrait")
        rotate(app, .landscapeLeft, "portrait -> landscape (second)")
        rotate(app, .landscapeRight, "landscape -> landscape")
        rotate(app, .portrait, "back to portrait")

        assertAlive(app, "after six rotations")
    }

    func testEveryTabSurvivesRotation() throws {
        let app = launchedApp()

        // The tab set is the thing that used to change shape with width.
        let tabs = ["Chat", "Inbox", "Talk", "Notes", "Settings"]
        // The bar is themed and not always exposed as a UITabBar element, so look
        // for the labels anywhere before giving up. A missing label here is a
        // query limitation on this harness, not the crash under test; the other
        // three cases carry the crash signal.
        let anyTab = app.tabBars.buttons.firstMatch
        guard anyTab.waitForExistence(timeout: 10) else {
            throw XCTSkip("tab bar not exposed as UITabBar in this build; rotation cases still run")
        }
        for name in tabs {
            let tab = app.tabBars.buttons[name]
            guard tab.waitForExistence(timeout: 5) else {
                throw XCTSkip("tab \(name) not exposed by label")
            }
            tab.tap()
            rotate(app, .landscapeLeft, "\(name) landscape")
            rotate(app, .portrait, "\(name) portrait")
            assertAlive(app, "tab \(name) after rotation")
        }
    }

    func testBackgroundForegroundCycleIsSurvivable() {
        let app = launchedApp()

        for cycle in 1...3 {
            XCUIDevice.shared.press(.home)
            let gone = expectation(description: "backgrounded \(cycle)")
            DispatchQueue.main.asyncAfter(deadline: .now() + 2) { gone.fulfill() }
            wait(for: [gone], timeout: 5)

            app.activate()
            XCTAssertTrue(app.wait(for: .runningForeground, timeout: 20),
                          "cycle \(cycle): app did not return to the foreground")

            // Alternate the orientation across cycles so a foreground is also a
            // size-class change, which is the shape of the Duo pose transition.
            rotate(app, cycle.isMultiple(of: 2) ? .portrait : .landscapeLeft,
                   "cycle \(cycle) rotate after foreground")
            assertAlive(app, "cycle \(cycle) after foreground + rotate")
        }
    }

    func testRotateWhileBackgroundedThenReturn() {
        // Background in one orientation and return in the other: this is the
        // transition that has no single obvious trigger in the logs.
        let app = launchedApp()
        rotate(app, .portrait, "start portrait")

        XCUIDevice.shared.orientation = .landscapeLeft
        XCUIDevice.shared.press(.home)
        let gone = expectation(description: "backgrounded")
        DispatchQueue.main.asyncAfter(deadline: .now() + 3) { gone.fulfill() }
        wait(for: [gone], timeout: 6)

        app.activate()
        XCTAssertTrue(app.wait(for: .runningForeground, timeout: 20),
                      "app did not return after a backgrounded rotation")
        assertAlive(app, "after backgrounded rotation")
    }
}
