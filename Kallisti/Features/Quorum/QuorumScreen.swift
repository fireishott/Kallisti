import SwiftUI

/// The Quorum tab: a list of saved meetings, and the live view while one is being recorded.
struct QuorumScreen: View {
    @Environment(QuorumStore.self) private var store

    var body: some View {
        ZStack {
            Design.Colors.background
                .ignoresSafeArea()

            if store.isMeetingActive {
                QuorumLiveView()
            } else {
                QuorumMeetingListView()
            }
        }
        .navigationTitle("Quorum")
        .task {
            await store.load()
        }
        .animation(Design.Motion.standard, value: store.isMeetingActive)
    }
}

/// One line under the controls that says what the operator can fix or should know.
struct QuorumMessages: View {
    @Environment(QuorumStore.self) private var store

    var body: some View {
        VStack(spacing: Design.Spacing.xs) {
            if let blocked = store.blockedReason {
                Text(blocked)
                    .font(Design.Typography.callout)
                    .foregroundStyle(Design.Colors.warning)
                    .accessibilityLabel("Cannot record: \(blocked)")
            }
            if let error = store.errorMessage {
                Text(error)
                    .font(Design.Typography.callout)
                    .foregroundStyle(Design.Colors.danger)
                    .accessibilityLabel("Error: \(error)")
            }
            if let status = store.statusMessage {
                Text(status)
                    .font(Design.Typography.caption)
                    .foregroundStyle(Design.Colors.secondaryForeground)
            }
        }
        .multilineTextAlignment(.center)
        .padding(.horizontal, Design.Spacing.lg)
    }
}
