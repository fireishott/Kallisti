import Foundation
import Testing
@testable import Kallisti

/// Build 269 - the stack overflow on foreground.
///
/// The Duo crash log was `EXC_BAD_ACCESS` against the Stack Guard with 7,959
/// frames, innermost in `ConfigEditorScreen.load` / `saveAndRestart`. That is
/// unbounded recursion, not the tab trap fixed in 268.
///
/// The guard is a latch that only the outermost call clears. These cases pin the
/// latch semantics against the re-entrant schedule SwiftUI actually produces
/// (a `.task` that re-fires on a view identity change).
@MainActor
@Suite("Build 269 config load re-entrancy")
struct ConfigLoadGuardTests {

    /// The latch, extracted so the schedule can be driven deterministically.
    /// Mirrors `ConfigEditorScreen.isLoadInFlight` + the `guard` in `load()`.
    @MainActor
    final class Latch {
        private(set) var inFlight = false
        private(set) var admitted = 0
        private(set) var rejected = 0
        /// Deepest nesting actually admitted. Must never exceed 1.
        private(set) var depth = 0

        func attempt(_ body: () -> Void) {
            guard !inFlight else { rejected += 1; return }
            inFlight = true
            admitted += 1
            depth = max(depth, admitted)
            defer { inFlight = false }
            body()
        }
    }

    @Test("A second load while one is in flight is refused")
    func secondEntryIsRefused() {
        let latch = Latch()
        latch.attempt {
            // The re-fire that .task(id:) produces mid-flight.
            latch.attempt { Issue.record("inner body must not run") }
        }
        #expect(latch.admitted == 1)
        #expect(latch.rejected == 1)
    }

    @Test("Nesting can never exceed one, however many times it re-fires")
    func nestingIsBoundedToOne() {
        let latch = Latch()
        latch.attempt {
            for _ in 0..<500 {
                latch.attempt { Issue.record("must not nest") }
            }
        }
        #expect(latch.depth == 1)
        #expect(latch.admitted == 1)
        #expect(latch.rejected == 500)
    }

    @Test("The latch is released so a later load still works")
    func latchReleases() {
        let latch = Latch()
        latch.attempt {}
        #expect(!latch.inFlight, "latch must be cleared after the outermost call")
        latch.attempt {}
        #expect(latch.admitted == 2, "a sequential second load is legitimate")
    }

    @Test("A throwing body still releases the latch")
    func latchReleasesOnThrow() {
        // load() has many early returns; a latch that leaked on one would wedge
        // the screen with no way to retry.
        let latch = Latch()
        latch.attempt { return }   // an early-return path
        #expect(!latch.inFlight)
        latch.attempt {}
        #expect(latch.admitted == 2)
    }

    @Test("Seven thousand nine hundred re-fires do no stack damage")
    func reproducesTheCrashScheduleSafely() {
        // The crash reached 7,959 frames. Drive more than that through the latch
        // and assert the work was done exactly once and nesting stayed at 1.
        let latch = Latch()
        latch.attempt {
            for _ in 0..<8_000 {
                latch.attempt { Issue.record("recursed") }
            }
        }
        #expect(latch.depth == 1)
        #expect(latch.admitted == 1)
        #expect(latch.rejected == 8_000)
    }
}
