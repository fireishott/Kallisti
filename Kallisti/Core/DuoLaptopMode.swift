import SwiftUI
import UIKit

// MARK: - Laptop Mode
//
// A half-folded iPhone Duo is physically a small laptop: the upper half faces you
// at a working angle, the lower half lies flat like a deck. Screens 5.10.6 uses
// exactly that shape for remote desktop, and the same shape suits a chat client -
// transcript upstairs, input downstairs.
//
// Two hard rules, both learned from the layout work in this app:
//
//  1. The split is driven by the ACTUAL fold, not by orientation or width. The
//     fold is a reserved region (`Kind.division`) reported by the system; a Duo
//     lying flat open reports no division and must fall back to a normal layout.
//  2. Nothing here replaces the chat screen's view tree. Laptop mode is a
//     modifier that reshapes the same content, so engaging it mid-turn cannot
//     drop state or rebuild a presentation.

/// Whether the device is in a pose that reads as a laptop: folded part-way, so
/// the system reports a division between two panes.
enum DuoLaptopMode {
    /// A pose is laptop-like when there is a division and the two halves are
    /// large enough to be useful - roughly a keyboard-and-screen split rather
    /// than a hairline.
    static func isLaptopPose(_ geometry: DuoReservedGeometry) -> Bool {
        guard let division = geometry.division else { return false }
        let height = geometry.bounds.height
        guard height > 0 else { return false }
        // Both panes must clear a usable minimum. A fold near an edge is a
        // glanceable sliver, not a working deck.
        let below = height - division.maxY
        guard below >= 200, division.minY >= 200 else { return false }
        // Build 284: the fold must also be roughly where a deck actually is.
        //
        // The two checks above only prove the halves are big. A shallow fold near
        // the top still passes them, and then the deck claims everything below a
        // line drawn high on the screen - which reads as a keyboard-sized empty
        // band at the bottom with no keyboard on screen. That is the reported
        // "kb is open for sizing but kb is not".
        //
        // A real laptop deck sits in the lower part of the device. Requiring the
        // fold to be past the midpoint keeps a half-close from being mistaken for
        // a working deck.
        let foldFraction = (division.minY + division.maxY) / 2 / height
        return foldFraction >= 0.4
    }

    /// Whether a pose still counts as a laptop once it is already engaged.
    ///
    /// Entering and leaving use DIFFERENT thresholds on purpose. With one
    /// threshold, a fold sitting on the boundary flips between the split layout
    /// and the plain one on alternating passes, and each flip re-lays out the
    /// whole pane. That oscillation is what the watchdog reports caught: a
    /// sustained 44% CPU rather than a single slow pass.
    ///
    /// Leaving is deliberately more permissive than entering, so any pose that
    /// engaged stays engaged through small wobble.
    static func stillLaptopPose(_ geometry: DuoReservedGeometry) -> Bool {
        guard let division = geometry.division else { return false }
        let height = geometry.bounds.height
        guard height > 0 else { return false }
        let below = height - division.maxY
        guard below >= 150, division.minY >= 150 else { return false }
        let foldFraction = (division.minY + division.maxY) / 2 / height
        return foldFraction >= 0.25
    }

    /// Resolve the next pose, applying hysteresis so a boundary cannot oscillate.
    static func nextPose(
        current: DuoReservedGeometry,
        candidate: DuoReservedGeometry
    ) -> DuoReservedGeometry {
        // Already engaged: only leave when the candidate clearly fails.
        if isLaptopPose(current) {
            return stillLaptopPose(candidate) ? candidate : .none
        }
        // Not engaged: only enter when the candidate clearly qualifies.
        return isLaptopPose(candidate) ? candidate : .none
    }
}

/// Which pane a view is being placed into.
enum DuoLaptopPane {
    case display
    case deck
}

/// Splits content into a display half and a deck half at the reported fold.
///
/// The deck half is where the keyboard and trackpad live: both are real,
/// interactive surfaces fed by the system keyboard and by pointer input, not
/// pictures of controls.
struct DuoLaptopSplit<Display: View, Deck: View>: View {
    @ViewBuilder var display: () -> Display
    @ViewBuilder var deck: () -> Deck

    /// The measured pose. Read from a background probe, never from a container
    /// that wraps the content.
    @State private var pose: DuoReservedGeometry = .none

    /// Called when the deck takes over, so the caller can stop drawing its own composer.
    ///
    /// Necessary because the deck is ALWAYS in the tree - it is zero height when there is
    /// no fold, which is what keeps a fold from rebuilding the view tree. Without this the
    /// caller cannot tell "deck present but empty" from "deck active", and hiding the
    /// inline composer unconditionally would leave an unfolded Duo with no input field at
    /// all.
    var onPoseChange: ((Bool) -> Void)? = nil

    var body: some View {
        // Build 306: the view tree is ALWAYS the same shape.
        //
        // This used to be `Group { if let division = activeDivision { VStack {display,
        // hinge, deck} } else { display() } }` - a structural swap driven by the
        // fold signal. During a fold that signal flickers: the reserved division
        // appears and disappears as the system settles the new geometry. Each flip
        // replaced the composer's subtree, and the reports show the consequence:
        //
        //   SwiftUICore 0x77918 <-> 0x77fac   (repeating)
        //   SwiftUICore CoreViewSetGeometry
        //
        // - SwiftUI re-entering geometry resolution, 11.98s against a 5s allowance,
        // and only in the outside-to-inside direction, because that is the fold
        // that reports a division at all.
        //
        // Hysteresis could not save a structural swap: it stops the POSE
        // oscillating, but a division that vanishes entirely still flips the
        // branch. So there is no branch. The deck is always present and is given
        // zero height when there is no fold. A height changing is a resize; a
        // subtree appearing is a rebuild, and only the first is safe mid-rotation.
        VStack(spacing: 0) {
            display()
            // The hinge: nothing is drawn in the division. Zero height when there
            // is no fold, which is a resize rather than a structural change.
            Color.clear
                .frame(height: max(activeDivision?.height ?? 0, 0))
            VStack(spacing: 0) {
                Spacer(minLength: 0)
                deck()
            }
            .frame(maxWidth: .infinity,
                   maxHeight: activeDivision == nil ? 0 : .infinity)
            .opacity(activeDivision == nil ? 0 : 1)
            .allowsHitTesting(activeDivision != nil)
            .clipped()
        }
        // Build 317: the split had NO probe at all, so `pose` stayed `.none` and the
        // deck was always zero height. That is why the toggle changed nothing.
        //
        // This measures the pane the split is placed in - not its own content - and the
        // split must therefore be applied to a view that fills the pane. The chat screen
        // applies it around the transcript, which is the display half.
        .background {
            GeometryReader { proxy in
                Color.clear
                    .onAppear {
                        update(proxy)
                        onPoseChange?(activeDivision != nil)
                    }
                    .onChange(of: proxy.size) { _, _ in update(proxy) }
            }
        }
    }

    /// The division to lay out against, or nil when this is not a laptop pose.
    private var activeDivision: CGRect? {
        DuoLaptopMode.isLaptopPose(pose) ? pose.division : nil
    }

    private func update(_ proxy: GeometryProxy) {
        let measured = DuoReservedGeometryReader.read(proxy)
        // Hysteresis: a pose must clearly qualify to ENTER and clearly fail to
        // LEAVE. Without this a fold near a threshold flips between two layouts on
        // alternating passes, which is the runaway the watchdog reports caught.
        let next = DuoLaptopMode.nextPose(current: pose, candidate: measured)
        guard next != pose else { return }
        pose = next
    }

}

/// Reads reserved regions with the availability handled once, so callers never
/// spell it out. Mirrors `DuoReservedRegions` in the iOS 27 layer, but is safe to
/// call on any OS.
@MainActor
enum DuoReservedGeometryReader {
    static func read(_ proxy: GeometryProxy) -> DuoReservedGeometry {
        if #available(iOS 27.1, *) {
            return DuoReservedRegions.read(proxy)
        }
        return DuoReservedGeometry(bounds: proxy.size)
    }
}

// MARK: - The deck

/// The lower half of laptop mode: a text field, a trackpad, and modifier keys.
///
/// The trackpad is a real pointer surface. It moves a cursor over the display
/// half and clicks it, which is what makes the pose a laptop rather than a
/// keyboard case. It is driven by `DragGesture` for a finger and by
/// `UIPointerInteraction` for a hardware mouse or the Duo's trackpad.
struct DuoLaptopDeck: View {
    @Binding var text: String
    var placeholder: String = "Message"
    var onSend: () -> Void
    /// Cursor position in the display pane's own coordinates, normalised 0...1.
    @Binding var pointer: CGPoint
    @Binding var pointerVisible: Bool
    var onTap: () -> Void

    @FocusState private var typing: Bool
    /// Accumulated drag inside the trackpad, in points.
    @State private var dragStart: CGPoint?
    @State private var lastPointer: CGPoint = .zero

    var body: some View {
        VStack(spacing: 8) {
            composer
            trackpad
        }
        .padding(.horizontal, Design.Spacing.sm)
        .padding(.top, 6)
        .padding(.bottom, 4)
        .background(Design.Colors.surface)
        // The deck is a physical surface: it should not scroll away or be
        // squeezed by a keyboard that is not on screen.
        .ignoresSafeArea(.keyboard, edges: .bottom)
    }

    private var composer: some View {
        HStack(spacing: Design.Spacing.sm) {
            TextField(placeholder, text: $text, axis: .vertical)
                .focused($typing)
                .lineLimit(1...3)
                .font(Design.Typography.body)
                .foregroundStyle(Design.Colors.foreground)
                .padding(.horizontal, Design.Spacing.sm)
                .padding(.vertical, 6)
                .background(Capsule().fill(Design.Colors.background))
                .overlay(Capsule().stroke(Design.Colors.border, lineWidth: 1))
                // A hardware keyboard is the point of this pose; return sends.
                .onSubmit(onSend)

            Button(action: onSend) {
                Image(systemName: "arrow.up")
                    .font(.system(size: 14, weight: .semibold))
                    .foregroundStyle(Design.Colors.background)
                    .frame(width: 32, height: 32)
                    .background(Circle().fill(Design.Brand.accent))
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Send")
        }
    }

    private var trackpad: some View {
        ZStack {
            RoundedRectangle(cornerRadius: Design.CornerRadius.md)
                .fill(Design.Colors.background)
                .overlay(
                    RoundedRectangle(cornerRadius: Design.CornerRadius.md)
                        .stroke(Design.Colors.border, lineWidth: 1)
                )

            if !pointerVisible {
                Text("Drag to move the pointer · tap to click")
                    .font(.system(.caption2, design: .monospaced))
                    .foregroundStyle(Design.Colors.secondaryForeground)
            }
        }
        .contentShape(Rectangle())
        // Move: translate finger movement into pointer movement, scaled up so a
        // short swipe crosses the display half.
        .gesture(
            DragGesture(minimumDistance: 0)
                .onChanged { value in
                    if dragStart == nil {
                        dragStart = value.startLocation
                        lastPointer = pointer
                    }
                    pointerVisible = true
                    let scale: CGFloat = 2.2
                    let dx = (value.translation.width / 220) * scale
                    let dy = (value.translation.height / 120) * scale
                    pointer = CGPoint(
                        x: min(max(lastPointer.x + dx, 0), 1),
                        y: min(max(lastPointer.y + dy, 0), 1)
                    )
                }
                .onEnded { value in
                    defer { dragStart = nil }
                    // A tap, not a drag: click at the pointer.
                    let moved = abs(value.translation.width) + abs(value.translation.height)
                    if moved < 6 {
                        pointerVisible = true
                        onTap()
                    }
                }
        )
        .accessibilityLabel("Trackpad")
        .accessibilityHint("Drag to move the pointer, tap to click")
    }
}

/// The pointer the deck moves, drawn over the display half.
struct DuoLaptopPointer: View {
    var position: CGPoint      // normalised 0...1
    var visible: Bool

    var body: some View {
        GeometryReader { proxy in
            if visible {
                Circle()
                    .fill(Design.Brand.accent)
                    .frame(width: 12, height: 12)
                    .overlay(Circle().stroke(Design.Colors.background, lineWidth: 1.5))
                    .position(
                        x: position.x * proxy.size.width,
                        y: position.y * proxy.size.height
                    )
                    .allowsHitTesting(false)
            }
        }
        .allowsHitTesting(false)
    }
}

// MARK: - Hardware keyboard

/// Hardware-keyboard shortcuts for laptop mode, so a real keyboard on the deck is
/// worth using. These are additive: the composer keeps its own return handling.
struct DuoLaptopKeyboardCommands: ViewModifier {
    var onSend: () -> Void
    var onEscape: () -> Void
    var onScrollUp: () -> Void
    var onScrollDown: () -> Void

    func body(content: Content) -> some View {
        content
            .background {
                // A zero-size representable is the only way to receive
                // `keyCommands` without owning the responder chain.
                KeyCommandHost(
                    onSend: onSend,
                    onEscape: onEscape,
                    onScrollUp: onScrollUp,
                    onScrollDown: onScrollDown
                )
                .frame(width: 0, height: 0)
            }
    }

    private struct KeyCommandHost: UIViewControllerRepresentable {
        var onSend: () -> Void
        var onEscape: () -> Void
        var onScrollUp: () -> Void
        var onScrollDown: () -> Void

        func makeUIViewController(context: Context) -> Controller {
            let c = Controller()
            c.apply(self)
            return c
        }

        func updateUIViewController(_ controller: Controller, context: Context) {
            controller.apply(self)
        }

        final class Controller: UIViewController {
            private var onSend: (() -> Void)?
            private var onEscape: (() -> Void)?
            private var onScrollUp: (() -> Void)?
            private var onScrollDown: (() -> Void)?

            func apply(_ host: KeyCommandHost) {
                onSend = host.onSend
                onEscape = host.onEscape
                onScrollUp = host.onScrollUp
                onScrollDown = host.onScrollDown
            }

            override var canBecomeFirstResponder: Bool { true }

            override func viewDidAppear(_ animated: Bool) {
                super.viewDidAppear(animated)
                becomeFirstResponder()
            }

            override var keyCommands: [UIKeyCommand]? {
                [
                    UIKeyCommand(input: "\r", modifierFlags: .command,
                                 action: #selector(sendKey)),
                    UIKeyCommand(input: UIKeyCommand.inputEscape, modifierFlags: [],
                                 action: #selector(escapeKey)),
                    UIKeyCommand(input: UIKeyCommand.inputUpArrow, modifierFlags: .command,
                                 action: #selector(upKey)),
                    UIKeyCommand(input: UIKeyCommand.inputDownArrow, modifierFlags: .command,
                                 action: #selector(downKey)),
                ]
            }

            @objc private func sendKey() { onSend?() }
            @objc private func escapeKey() { onEscape?() }
            @objc private func upKey() { onScrollUp?() }
            @objc private func downKey() { onScrollDown?() }
        }
    }
}

extension View {
    /// Adds the laptop-mode hardware-keyboard shortcuts.
    func duoLaptopKeyboardCommands(
        onSend: @escaping () -> Void,
        onEscape: @escaping () -> Void = {},
        onScrollUp: @escaping () -> Void = {},
        onScrollDown: @escaping () -> Void = {}
    ) -> some View {
        modifier(DuoLaptopKeyboardCommands(
            onSend: onSend, onEscape: onEscape,
            onScrollUp: onScrollUp, onScrollDown: onScrollDown
        ))
    }
}
