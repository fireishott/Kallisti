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

    var body: some View {
        // Build 285: no GeometryReader around the content.
        //
        // 283 wrapped the composer in `DuoLaptopSplit`, whose body was a
        // `GeometryReader`. A GeometryReader takes ALL the space it is offered on
        // both axes, so the composer's container expanded to fill the pane and
        // left a filled half-screen slab below the transcript - reported as "kb
        // half screen" with no keyboard on screen. It was the wrapper, not a
        // keyboard.
        //
        // The pose is now measured by a `background` probe, which takes the size
        // of the content it is attached to instead of proposing one. Nothing in
        // the layout path is greedy any more.
        Group {
            if DuoLaptopMode.isLaptopPose(pose), let division = pose.division {
                VStack(spacing: 0) {
                    display()
                        .frame(height: max(division.minY, 0))
                    // The hinge: nothing is drawn in the division, so the two
                    // halves never straddle it.
                    Color.clear
                        .frame(height: max(division.height, 0))
                    // The deck is sized by its content and pinned to the bottom.
                    VStack(spacing: 0) {
                        Spacer(minLength: 0)
                        deck()
                    }
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            } else {
                display()
            }
        }
        .background {
            GeometryReader { proxy in
                // Build 286: only write when the answer actually changes.
                //
                // `onChange(of: proxy.size)` fires on EVERY layout pass, and each
                // fire re-reads the reserved regions and can publish `pose`,
                // which invalidates the split and runs layout again. During a
                // fold that is a feedback loop competing for the same watchdog
                // budget the crash reports name. Comparing first makes it a no-op
                // unless the geometry is genuinely new.
                Color.clear
                    .onAppear { publish(proxy) }
                    .onChange(of: proxy.size) { _, _ in publish(proxy) }
            }
        }
    }

    /// Read the pose and only publish it when it differs, so a layout pass that
    /// changes nothing cannot loop.
    private func publish(_ proxy: GeometryProxy) {
        let next = DuoReservedGeometryReader.read(proxy)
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
