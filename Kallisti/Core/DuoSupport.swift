import SwiftUI

// MARK: - iPhone Duo support
//
// iPhone Duo is a foldable: a compact outer display, a large inner display, a
// camera above each one, and a fold that the system reports as a *reserved
// region* while the device is partially open. Apple's "Preparing your app for
// iPhone Duo" is blunt about what actually matters: resize, do not assume
// screen dimensions, key layout off size class and the containing view, and
// keep content out of reserved regions and out of the bars.
//
// Most of this file is that first half and it needs no new API - measure the
// pane, never the screen. That half is what build 265 ships and what is proven
// by tests and a local build.
//
// The second half - reading reserved regions and using the system's arrangement
// container - needs iOS 27.1 (SwiftUI `ReservedRegion`, `ArrangementView`,
// `toolbarVerticalEdge`, `ToolbarItemAxisBehavior`). Those symbols are not in
// the iOS 26.5 SDK that Xcode 26.6 on the MBP installs, so they are quarantined
// in `DuoSupport-iOS27.swift.txt` rather than compiled here. Shipping code that
// references them today would not build, and a `#if compiler(>=...)` guard
// cannot help when the SDK, not the compiler, is what lacks them.

// MARK: - Fold metrics

/// What a display reserves out of a view, expressed in that view's own
/// coordinates. Populated by the iOS 27.1 layer; all-nil everywhere else, which
/// is why every consumer must have a correct fallback.
struct DuoReservedGeometry: Equatable {
    /// The hinge/fold. Active only when the device is partially open.
    var division: CGRect?
    /// A camera or the Dynamic Island covering content.
    var occlusion: CGRect?
    /// The view's own size, as measured.
    var bounds: CGSize

    static let none = DuoReservedGeometry(bounds: .zero)

    /// Build from a measured pane. Pre-Duo callers use this and report no
    /// regions - the pane measurement alone already fixes the screen assumption.
    init(division: CGRect? = nil, occlusion: CGRect? = nil, bounds: CGSize = .zero) {
        self.division = division
        self.occlusion = occlusion
        self.bounds = bounds
    }

    var hasDivision: Bool { division != nil }
    var hasOcclusion: Bool { occlusion != nil }

    /// True when there is something to lay out around.
    var isEmpty: Bool { division == nil && occlusion == nil }

    /// A gap wide enough to matter. The fold's frame is a few points wide on
    /// current hardware, so anything at or below this is a hairline the layout
    /// can simply straddle.
    var splitIsMaterial: Bool {
        guard let division else { return false }
        return division.width >= 12
    }
}

// MARK: - Layout constants that used to be read off `UIScreen`

enum DuoMetrics {
    /// The share of the *pane* a "large" transcript or reasoning viewport may
    /// take. It was 52% of `UIScreen.main.bounds.height`, which on a Duo is the
    /// height of the whole panel while the view may only occupy the top or
    /// bottom half of it after a fold.
    static let largeViewportFraction: CGFloat = 0.52

    /// Never smaller than this, however short the pane is.
    static let largeViewportFloor: CGFloat = 240

    /// Clamp a large viewport to a fraction of the space it actually has, and
    /// never past that space.
    ///
    /// A zero or non-finite value means "not measured yet" (the first layout
    /// pass), so fall back to the floor rather than collapsing the view to
    /// nothing. When the pane is shorter than the floor - a genuinely short pane
    /// after a fold - the pane wins: the old `max(240, ...)` would push the
    /// viewport past its own container and clip it against the fold.
    static func clampedViewportHeight(available: CGFloat) -> CGFloat {
        guard available.isFinite, available > 0 else { return largeViewportFloor }
        let wanted = max(largeViewportFloor, available * largeViewportFraction)
        return min(wanted, available)
    }

    /// The width a composer's text actually wraps at, before layout has settled.
    /// The old fallback assumed the whole screen; on a Duo the composer can be
    /// one pane of a split or the narrower outer display.
    static func fallbackTextWidth(paneWidth: CGFloat, horizontalPadding: CGFloat) -> CGFloat {
        guard paneWidth.isFinite, paneWidth > 0 else { return 200 }
        return max(paneWidth - horizontalPadding * 4, 200)
    }
}

// MARK: - Size-class driven layout

/// Whether the current pane is laid out as one column or two.
///
/// This deliberately reads `horizontalSizeClass` rather than
/// `UIDevice.userInterfaceIdiom`. On a Duo the idiom stays `.phone` in every
/// pose, so idiom cannot tell a narrow outer display from a wide inner one, and
/// it cannot tell a split pane from a full-width one. Size class can.
enum DuoLayoutWidth {
    /// Two columns only when the pane is actually wide.
    static func isWide(_ horizontalSizeClass: UserInterfaceSizeClass?) -> Bool {
        horizontalSizeClass == .regular
    }
}

// MARK: - Fold-aware viewport sizing

/// Sizes a large transcript-style viewport against the *pane* it lives in
/// rather than the screen, and shrinks further when an occlusion would
/// otherwise cut through it.
struct DuoViewportHeight: ViewModifier {
    let maxAvailable: CGFloat
    let geometry: DuoReservedGeometry

    func body(content: Content) -> some View {
        content.frame(maxHeight: resolvedHeight)
    }

    var resolvedHeight: CGFloat {
        var available = maxAvailable
        if let occlusion = geometry.occlusion {
            // A camera above the pane eats into it. Its frame already carries
            // the margins that keep content clear of it.
            available -= occlusion.height
        }
        return DuoMetrics.clampedViewportHeight(available: max(available, 0))
    }
}

extension View {
    /// Clamp this view's height to a fraction of the pane, staying out of any
    /// active occlusion.
    func duoViewportHeight(
        available: CGFloat,
        geometry: DuoReservedGeometry = .none
    ) -> some View {
        modifier(DuoViewportHeight(maxAvailable: available, geometry: geometry))
    }
}
