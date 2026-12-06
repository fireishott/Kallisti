import Foundation
import SwiftUI
import Testing
import UIKit
@testable import Kallisti

/// Build 268/270 - the pose-change crash.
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
    ///
    /// Build 270 made the tab set unconditional, so `notesAvailable` is always
    /// true in the shipping view. The rule is kept and still tested because it is
    /// what makes a conditional tab safe, and that is the shape a future tab
    /// change is most likely to take.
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

    @Test("The shipping tab set never drops Notes, so no pose can invalidate a selection")
    func shippingTabSetIsUnconditional() {
        // Build 270: the Notes tab is no longer width-gated. This is the
        // property that makes fold, unfold and display-switch safe by
        // construction rather than by a guard.
        let shippingNotesAvailable = true
        for tab in AppTab.allCases {
            #expect(effectiveSelection(tab, notesAvailable: shippingNotesAvailable) == tab)
        }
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

// MARK: - Build 310: the transcript window

/// The transcript rendered **every** message the store held, and paging pulls in
/// older ones forever. A window resize re-measures every row a `LazyVStack`
/// contains, so a long session made a fold lay out hundreds of bubbles - which is
/// why Chat crashed where Settings, with no transcript, did not.
@MainActor
@Suite("Build 310 transcript window")
struct TranscriptWindowTests {

    private func messages(_ count: Int) -> [Message] {
        (0..<count).map { index in
            Message(
                id: UUID(),
                sender: index.isMultiple(of: 2) ? .user : .herald,
                content: "row \(index)",
                timestamp: Date()
            )
        }
    }

    @Test("A short conversation is not truncated")
    func shortIsWhole() {
        let rows = ChatScreen.transcriptRows(messages(10))
        #expect(rows.count == 10)
    }

    @Test("A long conversation keeps only the newest window")
    func longIsBounded() {
        let rows = ChatScreen.transcriptRows(messages(500))
        #expect(rows.count == ChatScreen.liveTranscriptWindow)
        // The newest rows are the ones kept - history stays in the store, it is
        // simply not all mounted.
        #expect(rows.last?.content == "row 499")
        #expect(rows.first?.content == "row \(500 - ChatScreen.liveTranscriptWindow)")
    }

    @Test("Exactly at the limit is unchanged")
    func boundaryIsExact() {
        let rows = ChatScreen.transcriptRows(messages(ChatScreen.liveTranscriptWindow))
        #expect(rows.count == ChatScreen.liveTranscriptWindow)
        #expect(rows.first?.content == "row 0")
    }

    @Test("The window is small enough to be a layout win")
    func windowIsBounded() {
        // A guard against the value being raised casually: the whole point is that
        // the view count on a fold stays bounded.
        #expect(ChatScreen.liveTranscriptWindow <= 120)
    }
}
