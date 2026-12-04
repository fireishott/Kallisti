import SwiftUI

// MARK: - Device Class

/// Detects whether the current device is an iPad or iPhone.
///
/// Build 265: this is a *capability* check, not a layout decision. Apple's
/// iPhone Duo guidance is explicit that layout must key off size class and the
/// containing view's geometry, never `userInterfaceIdiom` - a Duo reports
/// `.phone` in every pose, so idiom cannot tell a 300pt folded pane from a
/// 900pt open one. Use `DuoLayoutWidth.isWide` and the pane's own bounds for
/// anything that is about width; keep this for what it actually answers, which
/// is whether the hardware has an iPad-sized feature set (the Notes workspace,
/// the iPad-only defaults).
enum DeviceClass {
    case phone
    case pad

    /// The device class for the current device.
    @MainActor
    static let current: DeviceClass = {
        switch UIDevice.current.userInterfaceIdiom {
        case .pad:  return .pad
        case .phone: return .phone
        default:    return .phone
        }
    }()

    /// `true` when running on an iPad.
    @MainActor static var isPad: Bool { current == .pad }

    /// `true` when running on an iPhone (or iPod touch, or iPhone Duo in any
    /// pose - the idiom does not change when a Duo is opened).
    @MainActor static var isPhone: Bool { current == .phone }

// Deliberately NOT provided: a `hasWideRoom(sizeClass)` helper.
//
// Build 265 added one and used it to gate the Notes tab, a Settings section and
// the chat toolbar on available width. Every one of those caused a reported
// crash, because on a phone landscape is `.regular` and portrait is `.compact`,
// so the gate flipped on *every rotation* and the fold gate flipped on every
// pose. A conditional like that replaces view structure during an orientation
// transition instead of resizing it, and SwiftUI does not survive that.
//
// Width belongs in layout decisions (a fraction of the pane, `ViewThatFits`),
// never in a decision about which views exist. Structural gates stay on the
// device idiom, which cannot change while the process is running.
}
