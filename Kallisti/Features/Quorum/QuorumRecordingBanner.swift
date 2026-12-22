import SwiftUI

/// A strip over every other tab while a meeting is being recorded, so the operator can use
/// Chat, Notes or Settings without forgetting the microphone is live, and get back to the
/// meeting in one tap.
struct QuorumRecordingBanner: View {
    @Environment(QuorumStore.self) private var store
    @Environment(TabRouter.self) private var router

    private var isVisible: Bool {
        store.isMeetingActive && router.selectedTab != .quorum
    }

    var body: some View {
        Group {
            if isVisible {
                HStack(spacing: Design.Spacing.sm) {
                    Circle()
                        .fill(store.state == .recording ? Design.Colors.danger : Design.Colors.warning)
                        .frame(width: 10, height: 10)
                    Text(label)
                        .font(Design.Typography.status)
                        .foregroundStyle(Design.Colors.foreground)
                        .monospacedDigit()
                    Spacer(minLength: Design.Spacing.xs)
                    if store.state == .recording || store.state == .paused {
                        Button {
                            if store.state == .paused { store.resume() } else { store.pause() }
                        } label: {
                            Image(systemName: store.state == .paused ? "play.fill" : "pause.fill")
                                .font(.system(size: Design.Size.iconSmall))
                                .foregroundStyle(Design.Colors.foreground)
                                .frame(width: Design.Size.minTapTarget, height: Design.Size.minTapTarget)
                        }
                        .accessibilityLabel(store.state == .paused ? "Resume recording" : "Pause recording")
                    }
                }
                .padding(.leading, Design.Spacing.md)
                .padding(.trailing, Design.Spacing.xs)
                .background(Design.Colors.surface2, in: Capsule())
                .overlay(Capsule().stroke(Design.Colors.border, lineWidth: 1))
                .padding(.horizontal, Design.Spacing.md)
                .padding(.top, Design.Spacing.xxs)
                .contentShape(Capsule())
                .onTapGesture { router.switchToTab(.quorum) }
                .accessibilityElement(children: .contain)
                .accessibilityLabel("Meeting \(label). Double tap to open Quorum.")
                .accessibilityAddTraits(.isButton)
                .transition(.move(edge: .top).combined(with: .opacity))
            }
        }
        .animation(Design.Motion.standard, value: isVisible)
    }

    private var label: String {
        switch store.state {
        case .recording: "Recording meeting \(QuorumClock.format(store.elapsed))"
        case .paused: "Meeting paused \(QuorumClock.format(store.elapsed))"
        case .summarising: "Summarising meeting"
        case .idle: ""
        }
    }
}
