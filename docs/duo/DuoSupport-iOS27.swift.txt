// ============================================================================
// iPhone Duo, second layer: reserved regions, arrangement view, vertical bars.
//
// STATUS: NOT COMPILED. Parked on 2026-12-03 (build 265).
//
// Every symbol below is iOS 27.1. The attached MBP runs Xcode 26.6, which ships
// the iOS 26.5 SDK; that SDK's SwiftUI.swiftinterface contains no
// `ArrangementView`, no `reservedRegions`, no `toolbarVerticalEdge`, and no
// `ToolbarItemAxisBehavior` (verified by grep against
// iPhoneOS26.5.sdk/.../SwiftUI.swiftinterface - zero hits for each, and the
// highest availability token in the whole interface is iOS 26.4).
//
// A `#if compiler(>=...)` guard does not help: the compiler is new enough, the
// SDK is not. `if #available(iOS 27.1, *)` still requires the *symbol* to exist
// at compile time. So this file is kept as `.txt` and restored to Sources only
// once Xcode 27 is installed.
//
// TO ENABLE:
//   1. Install Xcode 27 (or a 27.x SDK) on the build Mac and select it.
//   2. Run scripts/enable-duo-ios27.sh --apply. It proves the symbols exist in
//      the SELECTED SDK, renames this file to
//      Kallisti/Core/DuoSupport-iOS27.swift, hand-registers it in the pbxproj
//      (xcodegen is not installed on the build Mac), and builds.
//   3. `if #available(iOS 27.1, *)` then selects it at runtime. Nothing else in
//      the app changes - the pane-measurement work in DuoSupport.swift is what
//      the rest of the app already uses.
//
// VERIFIED ENABLED 2026-12-04 on Xcode 27.2 / iPhoneOS27.2.sdk:
//   ArrangementView          SwiftUICore
//   reservedRegions          SwiftUICore
//   toolbarVerticalEdge      SwiftUICore
//   ToolbarItemAxisBehavior  SwiftUI
// All four are @available(anyAppleOS 27.1, *). Note the split: grepping only
// SwiftUI.swiftinterface makes three of them look absent.
// ============================================================================
//
// This is a standalone source file, so it must import SwiftUI itself. The
// symbols it uses are split across two modules: ArrangementView,
// ReservedRegion/reservedRegions and toolbarVerticalEdge are SwiftUICore;
// ToolbarItemAxisBehavior is SwiftUI. `import SwiftUI` re-exports both.

import SwiftUI

// MARK: - Reading reserved regions

@MainActor
enum DuoReservedRegions {
    /// Read the active reserved regions for a view.
    ///
    /// The system returns only the regions that overlap `proxy`, and only
    /// *active* ones by default - which is exactly what a layout wants: the fold
    /// is inactive when the device is flat open, so a fully open Duo lays out as
    /// one pane with no special case.
    @available(iOS 27.1, *)
    static func read(_ proxy: GeometryProxy) -> DuoReservedGeometry {
        let divisions = proxy.reservedRegions(kind: .division)
        let occlusions = proxy.reservedRegions(kind: .occlusion)
        return DuoReservedGeometry(
            division: mergedFrame(of: divisions),
            occlusion: mergedFrame(of: occlusions),
            bounds: proxy.size
        )
    }

    /// Union the active regions of one kind into a single frame. A Duo reports
    /// one fold and, at most, one camera per view; if a future device reports
    /// more, the union is still the right answer for "what must I stay out of".
    @available(iOS 27.1, *)
    private static func mergedFrame(of regions: [ReservedRegion]) -> CGRect? {
        regions
            .filter(\.isActive)
            .map(\.frame)
            .reduce(into: CGRect?.none) { union, frame in
                guard frame.width > 0 || frame.height > 0 else { return }
                union = union.map { $0.union(frame) } ?? frame
            }
    }
}

// MARK: - Fold-aware container

/// A `GeometryReader` that hands its reader the measured reserved regions.
/// Below iOS 27.1 it measures the pane and reports no regions.
struct DuoAware<Content: View>: View {
    @ViewBuilder var content: (DuoReservedGeometry) -> Content

    var body: some View {
        GeometryReader { proxy in
            if #available(iOS 27.1, *) {
                content(DuoReservedRegions.read(proxy))
            } else {
                content(DuoReservedGeometry(bounds: proxy.size))
            }
        }
    }
}

// MARK: - Two-pane arrangement for partially folded layouts

/// Lays two related views out for the current pose using the system's own
/// arrangement container, so the fold, the outer display, and camera occlusions
/// are handled by the framework instead of by us.
///
/// Below iOS 27.1 - and on every device without an arrangement view - this is a
/// plain container that shows only the primary view, which is what the app does
/// today. Do not put one inside a navigation split view, list, scroll view or
/// other container that lays out its own children (Apple calls this out: part of
/// the view can end up unreachable).
struct DuoArrangement<Primary: View, Secondary: View>: View {
    enum Style {
        /// Side by side when wide, stacked when tall. For views currently laid
        /// out with an HStack/VStack.
        case split
        /// Layered, except on a folded display where they sit either side of the
        /// fold. For views currently stacked with a ZStack.
        case overlay
    }

    let style: Style
    @ViewBuilder var primary: () -> Primary
    @ViewBuilder var secondary: () -> Secondary

    var body: some View {
        if #available(iOS 27.1, *) {
            switch style {
            case .split:
                ArrangementView {
                    primary()
                } secondary: {
                    secondary()
                }
                .arrangementViewStyle(.split)
            case .overlay:
                ArrangementView {
                    primary()
                } secondary: {
                    secondary()
                }
                .arrangementViewStyle(.overlay)
            }
        } else {
            primary()
        }
    }
}

// MARK: - Bar presentation

/// Whether the system presents navigation, tool, and tab bars vertically down
/// the side of the display, as it does on the outer display and on some
/// inner-display placements.
@MainActor
enum DuoBars {
    /// `nil` means the system is not presenting a vertical bar.
    static func verticalEdge(in environment: EnvironmentValues) -> HorizontalEdge? {
        if #available(iOS 27.1, *) {
            return environment.toolbarVerticalEdge
        }
        return nil
    }
}

// ============================================================================
// Bar-item guidance for when this layer is enabled (no code, just the rules).
//
// The system will not present a toolbar item vertically unless it has an icon:
//   - icon only            -> used vertically
//   - icon or title        -> icon or title horizontally, icon preferred
//   - icon + title         -> both in the overflow menu
//   - title, no icon       -> NOT presented vertically
//   - custom view          -> NOT presented vertically
//
// So: every ToolbarItem that must survive a vertical bar needs a Label (SF
// Symbol) rather than a bare Text or a custom view. Kallisti's toolbars are
// already icon-first, which is why nothing had to change here for 265 - but the
// next toolbar item added must keep that.
//
// Placement rules when vertical:
//   - top of the bar is for primary navigation (Back/Close), then prominent
//     actions (Done)
//   - semantic ToolbarItemPlacement groups related items
//   - .topBarPinnedTrailing for a prominent Done
//   - .cancellationAction for a custom Back/Close
//   - axisBehavior(.horizontalOnly) removes an item from vertical bars
//   - visibilityPriority orders what the overflow menu keeps last
//   - ToolbarOverflowMenu / additionalOverflowItems put items straight into the
//     overflow menu
// ============================================================================
