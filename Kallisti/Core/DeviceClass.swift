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

    /// Whether the phone-class hardware can present a wide pane at all.
    ///
    /// A Duo's inner display is iPad-wide, and the iPad-only surfaces are gated
    /// on "is this a phone" today. Gating on width instead means Notes and the
    /// iPad defaults appear on a Duo exactly when there is room for them, and
    /// stay hidden on the outer display. This is the replacement for
    /// `!isPhone` at those call sites.
    @MainActor
    static func hasWideRoom(_ horizontalSizeClass: UserInterfaceSizeClass?) -> Bool {
        if isPad { return true }
        return DuoLayoutWidth.isWide(horizontalSizeClass)
    }
}
