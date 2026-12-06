import SwiftUI
import UIKit

/// Displays a Herald message's streamed reasoning / chain-of-thought.
///
/// While the answer streams, reasoning shows as a live tail: the newest lines at
/// full weight, older lines fading toward the top of a clipped viewport, under a
/// shimmering "Thinking… Xs" header.  Once the answer arrives it collapses to a
/// tappable "Thought for Xs" row.
///
/// Build 128.56: two-level expand. The default small viewport (132pt) auto-expands
/// when the turn starts and collapses when it finishes. A dedicated expand control
/// in the header switches to a large monitor viewport (roughly half the screen
/// height) so the live reasoning is easy to read while it streams; tapping the
/// header chevron still collapses/expands the small view.
struct ReasoningView: View {
    let reasoning: String
    let isStreaming: Bool
    let duration: TimeInterval?
    /// When this turn began, from the message it belongs to.
    ///
    /// The counter used to run off `@State startedAt = .now`, reset by
    /// `.task(id: isStreaming)`. That task runs on every re-mount as well as on an
    /// id change, and a streaming assistant message re-mounts constantly while
    /// deltas arrive - so `startedAt` was pushed to `.now` several times a second
    /// and the label read "Thinking... 0s" for the whole turn. Measured on
    /// 2026-11-28: a 9-minute turn showed 0s while 47 KB of reasoning streamed
    /// beneath it. The caller's own timestamp cannot drift like that.
    var startedAt: Date?

    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var isExpanded = false
    @State private var isLarge = false
    @State private var shimmerPhase: CGFloat = -1
    /// Only used when the caller supplied no start date.
    @State private var mountedAt: Date = .now

    /// The moment the counter measures from.
    private var tickFrom: Date { startedAt ?? mountedAt }

    private let streamingViewportHeight: CGFloat = 132
    /// Build 128.56: large monitor viewport - ~52% of the height it can spare so
    /// a long reasoning tail can be watched without fighting the chat layout.
    ///
    /// Build 265: measured against this view's pane, not `UIScreen`. On iPhone
    /// Duo the screen is the whole panel while this view can be one half of a
    /// fold, so a screen-relative 52% could exceed its own container and clip
    /// the tail against the fold. Callers pass the pane height; a call site that
    /// passes nothing keeps the pre-Duo screen figure.
    private var largeViewportHeight: CGFloat {
        DuoMetrics.clampedViewportHeight(
            available: effectiveAvailableHeight
        )
    }

    /// The pane this view may occupy. Supplied by the caller, which measures it
    /// once and quantises it, so this does not measure itself.
    private var effectiveAvailableHeight: CGFloat {
        availableHeight ?? UIScreen.main.bounds.height
    }

    /// Height this view may occupy. `nil` means "not supplied" and falls back to
    /// the screen so unmigrated call sites behave exactly as before.
    var availableHeight: CGFloat?

    // Build 292: the pane comes in as a parameter, NOT from a geometry callback.
    //
    // 288 had this view measure itself with `onGeometryChange`. That put a state
    // write inside every reasoning bubble, so a rotation fired N callbacks and N
    // invalidations - the `setFrame` storm the rotate watchdog reports show at
    // 30.32s CPU. One measurement in the parent, quantised, is enough.


    private var viewportHeight: CGFloat {
        isLarge ? largeViewportHeight : streamingViewportHeight
    }

    var body: some View {
        VStack(alignment: .leading, spacing: Design.Spacing.xs) {
            header
            if showBody { body(for: reasoning) }
        }
        .padding(.horizontal, Design.Spacing.sm)
        .padding(.vertical, Design.Spacing.xs)
        .background(Design.Colors.surface.opacity(0.5))
        .clipShape(RoundedRectangle(cornerRadius: Design.CornerRadius.md))
        .overlay(
            RoundedRectangle(cornerRadius: Design.CornerRadius.md)
                .stroke(isStreaming ? Design.Brand.accent.opacity(0.35) : Design.Colors.divider,
                        lineWidth: 1)
        )
        // task(id:) so state re-syncs on value change AND on LazyVStack re-mount.
        .task(id: isStreaming) {
            if isStreaming {
                // Do NOT touch the clock here. This task re-runs on every re-mount,
                // and resetting the start on each one froze the counter at 0s.
                isExpanded = true
                guard !reduceMotion else { return }
                withAnimation(.linear(duration: 1.6).repeatForever(autoreverses: false)) {
                    shimmerPhase = 2
                }
            } else {
                shimmerPhase = -1
                withAnimation(reduceMotion ? nil : Design.Motion.standard) {
                    isExpanded = false
                    isLarge = false
                }
            }
        }
        .animation(reduceMotion ? nil : Design.Motion.standard, value: isLarge)
    }

    // MARK: - Body

    @ViewBuilder
    private func body(for text: String) -> some View {
        let lines = text.split(separator: "\n", omittingEmptySubsequences: false).map(String.init)
        let content = VStack(alignment: .leading, spacing: 2) {
            ForEach(Array(lines.enumerated()), id: \.offset) { index, line in
                Text(line)
                    .font(.system(.footnote, design: .default))
                    .italic()
                    .foregroundStyle(
                        Design.Colors.secondaryForeground.opacity(opacity(for: index, of: lines.count))
                    )
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .id(index)
            }
        }
        .textSelection(.enabled)

        if isStreaming {
            ScrollViewReader { proxy in
                ScrollView(.vertical, showsIndicators: true) {
                    content
                }
                .frame(maxHeight: viewportHeight)
                .onChange(of: lines.count) {
                    withAnimation(reduceMotion ? nil : .easeOut(duration: 0.18)) {
                        proxy.scrollTo(max(lines.count - 1, 0), anchor: .bottom)
                    }
                }
            }
            .transition(.opacity)
        } else {
            // Build 300: a finished thought is clipped, not scrollable.
            //
            // 128.61 wrapped every completed thought in its own `ScrollView` so
            // the height cap had something to scroll. On a long session that is
            // one live UIScrollView per answered turn, and the fold reports show
            // what they cost:
            //
            //   -[UIScrollView _updatePockets]
            //   -[_UITAMICAdaptorView layoutSubviews]
            //   UniqueAnimationKeyForLayer -> CALayer setFrame
            //     <- willAnimateRotationToInterfaceOrientation
            //
            // Each scroll view re-pockets and allocates a layer animation per
            // window resize, so the cost scales with transcript length - which is
            // why this crash tracked session length across every build.
            //
            // `clipped` gives the same visible result for a finished thought: the
            // text is capped at the viewport and the header's expand control raises
            // the cap. Nothing scrolls inside a collapsed block, so the scroll view
            // was server-side machinery for a gesture nobody uses there.
            content
                .frame(maxHeight: viewportHeight, alignment: .top)
                .clipped()
                .transition(.opacity.combined(with: .move(edge: .top)))
        }
    }

    /// Newest line full strength; each earlier line steps down to a 0.4 floor.
    private func opacity(for index: Int, of total: Int) -> Double {
        guard isStreaming, total > 1 else { return 0.85 }
        let distance = Double(total - 1 - index)
        return max(0.4, 0.95 - distance * 0.11)
    }

    private var showBody: Bool { isExpanded }

    // MARK: - Header

    private var header: some View {
        HStack(spacing: Design.Spacing.xxs) {
            Button {
                // Collapse / expand the small view (chevron). Also collapses a
                // large view back to the small viewport.
                withAnimation(reduceMotion ? nil : Design.Motion.standard) {
                    isExpanded.toggle()
                    if isLarge { isLarge = false }
                }
            } label: {
                HStack(spacing: Design.Spacing.xs) {
                    Image(systemName: "brain")
                        .font(.system(size: 11, weight: .medium))
                        .foregroundStyle(isStreaming ? Design.Brand.accent : Design.Colors.secondaryForeground)

                    if isStreaming {
                        TimelineView(.periodic(from: tickFrom, by: 1)) { context in
                            shimmering(
                                Text("Thinking… \(Int(context.date.timeIntervalSince(tickFrom)))s")
                            )
                        }
                    } else {
                        Text(headerLabel)
                            .font(.system(.caption, weight: .medium))
                            .foregroundStyle(Design.Colors.secondaryForeground)
                    }
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel(isStreaming ? "Kallisti is thinking (tap to collapse or expand)" : headerLabel)

            Spacer(minLength: 0)

            // Build 128.56: dedicated expand control - flips between the small
            // viewport and the large monitor viewport. Enabled whenever the body
            // is showing (or a stream is in flight and auto-expanded).
            if showBody || (isStreaming && isExpanded) {
                Button {
                    withAnimation(reduceMotion ? nil : Design.Motion.standard) {
                        isLarge.toggle()
                        if isLarge { isExpanded = true }
                    }
                } label: {
                    Image(systemName: isLarge ? "arrow.down.right.and.arrow.up.left" : "arrow.up.left.and.arrow.down.right")
                        .font(.system(size: 11, weight: .semibold))
                        .foregroundStyle(isLarge ? Design.Brand.accent : Design.Colors.secondaryForeground)
                        .frame(width: 28, height: 28)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel(isLarge ? "Shrink thinking bubble" : "Expand thinking bubble")
            }

            // Chevron: reflects the small-view collapse state.
            Image(systemName: showBody ? "chevron.down" : "chevron.right")
                .font(.system(size: 10, weight: .semibold))
                .foregroundStyle(isStreaming ? Design.Brand.accent : Design.Colors.secondaryForeground)
                .frame(width: 16, height: 28)
                .contentShape(Rectangle())
                .onTapGesture {
                    withAnimation(reduceMotion ? nil : Design.Motion.standard) {
                        isExpanded.toggle()
                        if isLarge { isLarge = false }
                    }
                }
                .accessibilityLabel(showBody ? "Collapse thinking details" : "Expand thinking details")
        }
        .padding(.vertical, Design.Spacing.xxs)
    }

    /// A gradient sweep across the label.  Falls back to flat colour under
    /// Reduce Motion so nothing animates.
    @ViewBuilder
    private func shimmering(_ label: Text) -> some View {
        let styled = label
            .font(.system(.caption, weight: .medium))
            .monospacedDigit()

        if reduceMotion {
            styled.foregroundStyle(Design.Colors.secondaryForeground)
        } else {
            styled
                .foregroundStyle(Design.Colors.secondaryForeground)
                .overlay(
                    LinearGradient(
                        colors: [.clear, Design.Brand.accent, .clear],
                        startPoint: .leading, endPoint: .trailing
                    )
                    .frame(width: 90)
                    .offset(x: shimmerPhase * 90)
                    .blendMode(.plusLighter)
                )
                .mask(styled)
        }
    }

    private var headerLabel: String {
        if let duration, duration >= 1 { return "Thought for \(Int(duration.rounded()))s" }
        return "Thought process"
    }
}

#Preview {
    VStack {
        ReasoningView(
            reasoning: "Line one\nLine two\nLine three\nLine four\nLine five\nLine six\nLine seven\nLine eight",
            isStreaming: true,
            duration: nil
        )
        Spacer()
    }
    .padding()
    .background(Design.Colors.background)
}