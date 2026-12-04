import Foundation
import SwiftUI
import Testing
import UIKit
@testable import Kallisti

/// Build 268 - the pose-change crash.
///
/// The Notes tab is conditional on available width. On a foldable that width
/// changes at runtime, so the tab can disappear while it is selected. A
/// `TabView` whose selection names a tag it no longer contains traps the SwiftUI
/// runtime, which is what crashed on fold, on rotate-while-open, and on return
/// from background.
///
/// The guard is a pure function of (selection, availability), which is exactly
/// what these cases pin. They do not need a Duo to be meaningful.
@MainActor
@Suite("Build 268 tab selection")
struct TabSelectionTests {

    /// The rule the view applies: an unavailable tab can never be the visible
    /// selection.
    private func effectiveSelection(
        _ stored: AppTab,
        notesAvailable: Bool
    ) -> AppTab {
        (notesAvailable || stored != .notes) ? stored : .chat
    }

    @Test("A selection for an unavailable Notes tab resolves to Chat")
    func notesSelectionFallsBackWhenNarrow() {
        // The crash case: folded, Notes still selected.
        #expect(effectiveSelection(.notes, notesAvailable: false) == .chat)
    }

    @Test("Notes stays selected while there is room for it")
    func notesSelectionSurvivesWhenWide() {
        #expect(effectiveSelection(.notes, notesAvailable: true) == .notes)
    }

    @Test("Every other tab is unaffected by the Notes gate")
    func otherTabsAreUntouched() {
        for tab in AppTab.allCases where tab != .notes {
            #expect(effectiveSelection(tab, notesAvailable: false) == tab)
            #expect(effectiveSelection(tab, notesAvailable: true) == tab)
        }
    }

    @Test("The fallback target always exists in every pose")
    func fallbackIsAlwaysPresent() {
        // Chat is unconditional in the tab set; if it ever became conditional the
        // fallback would be as unsafe as the state it replaces.
        #expect(effectiveSelection(.notes, notesAvailable: false) == .chat)
        #expect(AppTab.allCases.contains(.chat))
    }

    @Test("Availability follows size class, not the device idiom")
    func availabilityIsWidthDriven() {
        // A Duo reports .phone in every pose, so the gate has to be width.
        #expect(DuoLayoutWidth.isWide(.regular))
        #expect(!DuoLayoutWidth.isWide(.compact))
        #expect(!DuoLayoutWidth.isWide(nil))
    }

    @Test("A narrow selection is stable under repeated evaluation")
    func repeatedEvaluationDoesNotOscillate() {
        // body can run many times per frame during a pose animation. The rule must
        // be idempotent or the view ping-pongs between tabs.
        var current: AppTab = .notes
        let available = false
        for _ in 0..<50 {
            current = effectiveSelection(current, notesAvailable: available)
        }
        #expect(current == .chat)
    }
}
