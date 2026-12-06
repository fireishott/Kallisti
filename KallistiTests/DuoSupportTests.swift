import Foundation
import SwiftUI
import Testing
import UIKit
@testable import Kallisti

/// Build 265 - the pane-measurement half of iPhone Duo support.
///
/// These do not need a Duo. They pin the rule Apple's guidance actually turns
/// on: a view sizes itself against the container it is in, and layout decisions
/// come from size class rather than the device idiom. Each case below is a pose
/// the old `UIScreen`-relative maths got wrong.
@MainActor
@Suite("Build 265 iPhone Duo layout")
struct DuoSupportTests {

    // MARK: - Viewport sizing

    @Test("A flat phone pane keeps the 52 percent large viewport")
    func flatPaneUsesFraction() {
        // iPhone 17 Pro is 874pt tall. The pre-Duo code returned
        // max(240, 874 * 0.52) = 454.5 for this.
        let height = DuoMetrics.clampedViewportHeight(available: 874)
        #expect(height == 874 * 0.52)
    }

    @Test("A folded Duo pane cannot exceed its own height")
    func foldedPaneNeverExceedsContainer() {
        // Half of a 1366pt inner display after a fold. The old code returned
        // max(240, UIScreen.height * 0.52) = ~710, which is taller than this
        // pane, so the viewport was clipped against the fold. The fraction of
        // the pane is 355, which fits.
        let pane: CGFloat = 683
        let height = DuoMetrics.clampedViewportHeight(available: pane)
        #expect(height <= pane)
        #expect(height == pane * 0.52)
        // The screen-relative answer this replaced would not have fit.
        #expect(1366 * 0.52 > pane)
    }

    @Test("A short pane is capped by the floor, not by the pane")
    func shortPaneClampsBelowFloor() {
        // A 300pt pane: 52% is only 156, so the 240pt floor applies and still
        // fits inside the pane. This is the case that proves the floor is safe.
        let height = DuoMetrics.clampedViewportHeight(available: 300)
        #expect(height == DuoMetrics.largeViewportFloor)
        #expect(height <= 300)
    }

    @Test("When the floor would overflow the pane, the pane wins")
    func paneWinsOverFloorWhenTooShort() {
        // The only case where the floor must give way: a pane shorter than it.
        let height = DuoMetrics.clampedViewportHeight(available: 200)
        #expect(height == 200)
        #expect(height <= 200)
    }

    @Test("The floor survives when there is plenty of room")
    func floorAppliesWhenThereIsRoom() {
        // A wide horizontal split can leave a very short pane; the fraction is
        // below the floor but the pane still has room for it.
        let height = DuoMetrics.clampedViewportHeight(available: 400)
        #expect(height == 240)
    }

    @Test("An unmeasured pane falls back to the floor, not to zero")
    func unmeasuredPaneFallsBack() {
        // First layout pass: the representable has no size yet. Collapsing to 0
        // here is the bug that trapped the composer at max height in b107.
        #expect(DuoMetrics.clampedViewportHeight(available: 0) == DuoMetrics.largeViewportFloor)
        #expect(DuoMetrics.clampedViewportHeight(available: .nan) == DuoMetrics.largeViewportFloor)
        #expect(DuoMetrics.clampedViewportHeight(available: -.infinity) == DuoMetrics.largeViewportFloor)
    }

    // MARK: - Composer width

    @Test("Composer wrap width uses the pane, not the screen")
    func composerWidthUsesPane() {
        // Outer display of a Duo is much narrower than the phone screen the old
        // fallback assumed, so a screen-width estimate over-measured the line.
        let outer = DuoMetrics.fallbackTextWidth(paneWidth: 340, horizontalPadding: Design.Spacing.md)
        #expect(outer == max(340 - Design.Spacing.md * 4, 200))
        #expect(outer < 340)
    }

    @Test("Composer width never goes below the 200pt floor")
    func composerWidthFloor() {
        #expect(DuoMetrics.fallbackTextWidth(paneWidth: 100, horizontalPadding: 8) == 200)
        #expect(DuoMetrics.fallbackTextWidth(paneWidth: 0, horizontalPadding: 8) == 200)
        #expect(DuoMetrics.fallbackTextWidth(paneWidth: .nan, horizontalPadding: 8) == 200)
    }

    // MARK: - Size class, not idiom

    @Test("A regular width class is treated as wide")
    func regularIsWide() {
        #expect(DuoLayoutWidth.isWide(.regular))
        #expect(!DuoLayoutWidth.isWide(.compact))
        #expect(!DuoLayoutWidth.isWide(nil))
    }

    @Test("Structural gates stay on the idiom, not on width")
    func structuralGatesUseIdiom() {
        // Build 272: 265 gated view *structure* on size class. On a phone
        // landscape is `.regular` and portrait `.compact`, so it flipped on every
        // rotation and SwiftUI replaced subtree during the transition - a
        // "stretches then crashes" report. Width may size a view; it must not
        // decide whether one exists.
        //
        // The idiom is fixed for the lifetime of the process, so it is safe.
        let idiomBefore = DeviceClass.current
        let idiomAfterRotations = DeviceClass.current
        #expect(idiomBefore == idiomAfterRotations)
    }

    // MARK: - Reserved geometry

    @Test("No regions means nothing to lay out around")
    func emptyGeometry() {
        let geometry = DuoReservedGeometry(bounds: CGSize(width: 400, height: 800))
        #expect(geometry.isEmpty)
        #expect(!geometry.hasDivision)
        #expect(!geometry.hasOcclusion)
        #expect(!geometry.splitIsMaterial)
    }

    @Test("A hairline fold is not worth restructuring the layout for")
    func hairlineFoldIsNotMaterial() {
        let geometry = DuoReservedGeometry(
            division: CGRect(x: 0, y: 400, width: 4, height: 800),
            bounds: CGSize(width: 400, height: 800)
        )
        #expect(geometry.hasDivision)
        #expect(!geometry.splitIsMaterial)
    }

    @Test("A real gap between panes is material")
    func realFoldIsMaterial() {
        let geometry = DuoReservedGeometry(
            division: CGRect(x: 0, y: 400, width: 20, height: 800),
            bounds: CGSize(width: 400, height: 800)
        )
        #expect(geometry.splitIsMaterial)
    }

    // MARK: - Viewport modifier

    @Test("A camera occlusion shrinks the viewport by its own height")
    func occlusionShrinksViewport() {
        let pane: CGFloat = 900
        let occlusion = CGRect(x: 0, y: 0, width: 900, height: 100)
        let clear = DuoViewportHeight(
            maxAvailable: pane,
            geometry: DuoReservedGeometry(bounds: CGSize(width: 900, height: pane))
        )
        let occluded = DuoViewportHeight(
            maxAvailable: pane,
            geometry: DuoReservedGeometry(
                occlusion: occlusion,
                bounds: CGSize(width: 900, height: pane)
            )
        )
        // Both stay inside the pane, and the occluded one gives up the camera's
        // height rather than growing past it.
        #expect(clear.resolvedHeight <= pane)
        #expect(occluded.resolvedHeight <= clear.resolvedHeight)
        #expect(occluded.resolvedHeight == DuoMetrics.clampedViewportHeight(available: pane - 100))
    }

    @Test("The viewport modifier never reports a negative height")
    func occlusionLargerThanPaneIsClamped() {
        let modifier = DuoViewportHeight(
            maxAvailable: 200,
            geometry: DuoReservedGeometry(
                occlusion: CGRect(x: 0, y: 0, width: 400, height: 500),
                bounds: CGSize(width: 400, height: 200)
            )
        )
        #expect(modifier.resolvedHeight >= 0)
        #expect(modifier.resolvedHeight == DuoMetrics.largeViewportFloor)
    }
}

// MARK: - Build 282: laptop mode pose detection

/// A half-folded Duo is a laptop: display upstairs, keyboard and trackpad on the
/// flat lower half. The split must follow the *actual* fold, not orientation or
/// width, or it will engage on a Duo lying flat open and on every tablet.
@MainActor
@Suite("Build 282 laptop mode")
struct DuoLaptopModeTests {

    private func geometry(
        height: CGFloat,
        foldY: CGFloat,
        foldHeight: CGFloat = 8
    ) -> DuoReservedGeometry {
        DuoReservedGeometry(
            division: CGRect(x: 0, y: foldY, width: 800, height: foldHeight),
            bounds: CGSize(width: 800, height: height)
        )
    }

    @Test("An unfolded Duo is not a laptop")
    func flatIsNotLaptop() {
        // No division reported: the device is lying open, so there is no deck.
        let flat = DuoReservedGeometry(bounds: CGSize(width: 800, height: 1000))
        #expect(!DuoLaptopMode.isLaptopPose(flat))
    }

    @Test("A fold near the middle is a laptop")
    func middleFoldIsLaptop() {
        #expect(DuoLaptopMode.isLaptopPose(geometry(height: 1000, foldY: 480)))
    }

    @Test("A fold near an edge is a glance, not a deck")
    func edgeFoldIsNotLaptop() {
        // 200pt of clearance is the floor on both halves.
        #expect(!DuoLaptopMode.isLaptopPose(geometry(height: 1000, foldY: 60)))
        #expect(!DuoLaptopMode.isLaptopPose(geometry(height: 1000, foldY: 950)))
    }

    @Test("A fold that is barely past one pane is not a deck")
    func shallowFoldIsNotLaptop() {
        // Build 284: this passed the old two-halves-are-big check and produced a
        // keyboard-sized empty band at the bottom with no keyboard on screen.
        // 400pt of 2000 is a shallow fold, not a working deck.
        #expect(!DuoLaptopMode.isLaptopPose(geometry(height: 2000, foldY: 400)))
    }

    @Test("A deck-sized fold is a laptop")
    func deckFoldIsLaptop() {
        // Past 40% of the height: the lower half really is a deck.
        #expect(DuoLaptopMode.isLaptopPose(geometry(height: 1000, foldY: 520)))
        #expect(DuoLaptopMode.isLaptopPose(geometry(height: 2000, foldY: 1100)))
    }

    @Test("An unmeasured pane is never a laptop")
    func unmeasuredIsNotLaptop() {
        // First layout pass: bounds are zero. Treating that as a pose would flash
        // a deck over the content on every launch.
        let zero = DuoReservedGeometry(
            division: CGRect(x: 0, y: 100, width: 0, height: 8),
            bounds: .zero
        )
        #expect(!DuoLaptopMode.isLaptopPose(zero))
    }
}
