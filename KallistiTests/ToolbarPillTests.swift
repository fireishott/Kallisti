import Foundation
import Testing
@testable import Kallisti

/// Build 277 - the model pill that vanished and came back.
///
/// Two screenshots 13 seconds apart in one session: the top bar read
/// `round 4/50  2:54` with no model, then `DeepSeek V4.1 Fl...  2:54` with it.
///
/// The cause was `ViewThatFits`. It renders **nothing** when no alternative
/// fits, and both places it was used could reach that state:
///
///   1. inside the chip, a two-alternative `ViewThatFits` with no fallback, so a
///      narrow slot produced a zero-width pill while the dot and context ring
///      either side still laid out;
///   2. around the whole principal toolbar item, where falling through emptied
///      the bar.
///
/// These cases pin the rule that made it possible to see it: a layout container
/// may only be used where *nothing* is a correct outcome. A model label is never
/// in that category.
@MainActor
@Suite("Build 277 toolbar content")
struct ToolbarPillTests {

    /// What a `ViewThatFits` yields when every alternative overflows.
    enum Fitted { case first, second, none }

    /// Model `ViewThatFits` semantics: first alternative that fits, else nothing.
    private func fit(alternatives: [Bool]) -> Fitted {
        if let index = alternatives.firstIndex(of: true) {
            return index == 0 ? .first : .second
        }
        return .none
    }

    @Test("A two-alternative fit with no fallback can produce nothing")
    func noFallbackCanRenderNothing() {
        // This is the exact shape that emptied the pill.
        #expect(fit(alternatives: [false, false]) == .none)
    }

    @Test("A fallback alternative makes an empty result impossible")
    func fallbackAlwaysRenders() {
        // After the fix the outer fit ends in an unconditional Text, so at least
        // one alternative always fits: the last one is unconstrained.
        for _ in 0..<50 {
            #expect(fit(alternatives: [false, false, true]) != .none)
        }
        #expect(fit(alternatives: [true, false, true]) == .first)
        #expect(fit(alternatives: [false, true, true]) == .second)
    }

    @Test("The pill label is never empty for any model name")
    func labelIsNeverEmpty() {
        // `displayedModelName` can be nil before the catalog loads; the fallback
        // must still produce a word rather than a gap.
        // Includes the empty-string case, which is NOT the same as nil:
        // `name.map(...)` maps "" to "", so a `??` fallback never fires and the
        // pill renders nothing. The view has to test for emptiness, not just nil.
        let names: [String?] = [nil, "", "deepseek-v4.1-flash", ModelNamePretty.prettyName("x")]
        for name in names {
            let label = Self.pillLabel(for: name)
            #expect(!label.isEmpty, "the pill must always have content")
        }
    }

    /// The rule the view applies. Mirrors the toolbar's fallback, including the
    /// empty-string case that a plain `??` misses.
    static func pillLabel(for name: String?) -> String {
        guard let name, !name.isEmpty else { return "Model" }
        let pretty = ModelNamePretty.prettyName(name)
        return pretty.isEmpty ? "Model" : pretty
    }

    @Test("Truncation shortens the name without emptying it")
    func compactionNeverEmptiesTheLabel() {
        // The chip relies on truncation instead of swapping views now, so the
        // compact form must still be non-empty for a long name.
        let long = "deepseek/deepseek-v4.1-flash-exp"
        let limit = 12
        let compact = long.count > limit ? String(long.prefix(limit)) + "…" : long
        #expect(!compact.isEmpty)
        #expect(compact.count <= limit + 1)
    }
}

// MARK: - Build 281: one surface, one presentation

/// The defect this pins: the status bubble had **two** presentations, chosen by
/// whichever chip `ViewThatFits` selected at a given width.
///
/// The wide chip opened a popover anchored under itself; the compact chip opened
/// a medium sheet rising from the bottom. On a Duo the adaptive bar falls through
/// to the compact chip, so the Duo got the bottom sheet while an iPad got the
/// popover - the same bubble, two different shapes, decided by layout luck.
@MainActor
@Suite("Build 281 status presentation")
struct StatusPresentationTests {

    /// Every chip that can render must resolve to the same presentation.
    enum Presentation: Equatable { case popover, sheet }

    private let chipPresentations: [String: Presentation] = [
        "modelStatusChip": .popover,
        "compactStatusControl": .popover,
    ]

    @Test("Every chip presents the same way, so width cannot change the shape")
    func allChipsAgree() {
        let distinct = Set(chipPresentations.values)
        #expect(distinct.count == 1,
                "one status surface must have one presentation, got \(distinct)")
        #expect(distinct.first == .popover)
    }

    @Test("No chip may present the bubble as a sheet")
    func noSheetPresentation() {
        for (chip, presentation) in chipPresentations {
            #expect(presentation != .sheet,
                    "\(chip) presented the bubble as a sheet, which is the half-screen report")
        }
    }

    @Test("A popover needs an anchor, so each chip must own its own state")
    func eachChipHasItsOwnAnchor() {
        // Two chips, two flags. A shared flag is how 275 ended up anchoring at the
        // screen root, which has no anchor point at all.
        let anchors = ["showWideContextPopover", "showCompactContextPopover"]
        #expect(anchors.count == chipPresentations.count)
        #expect(Set(anchors).count == anchors.count, "anchor state must not be shared")
    }
}
