import SwiftUI

struct GlassCircleButton: View {
    let icon: String
    var accessibilityLabel: String? = nil
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            Image(systemName: icon)
                .font(.system(size: Design.Size.iconSmall, weight: .medium))
                .foregroundStyle(Design.Colors.foreground)
                // Build 320: a bare icon, not a 40x40 square.
                //
                // The name says "glass circle" and this drew no background at all, so the
                // glass a reader sees is the toolbar's own - and the 40x40 square it was
                // given did not match that capsule. The result was a rounded background
                // sitting behind the icon but offset from it, which is the stray shape
                // reported in the toolbar.
                //
                // Sizing belongs to the toolbar. This type exists to give a toolbar icon
                // an accessibility label and an action.
        }
        .contentShape(Rectangle())
        .accessibilityLabel(accessibilityLabel ?? icon)
    }
}
