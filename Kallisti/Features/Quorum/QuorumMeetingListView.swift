import SwiftUI

/// Saved meetings, newest first, with the button that starts a new one.
struct QuorumMeetingListView: View {
    @Environment(QuorumStore.self) private var store

    var body: some View {
        Group {
            if store.meetings.isEmpty {
                emptyState
            } else {
                list
            }
        }
        .safeAreaInset(edge: .bottom) {
            VStack(spacing: Design.Spacing.sm) {
                QuorumMessages()
                newMeetingButton
            }
            .padding(.vertical, Design.Spacing.sm)
            .frame(maxWidth: .infinity)
            .background(Design.Colors.background.opacity(0.92))
        }
    }

    private var list: some View {
        List {
            ForEach(store.meetings) { meeting in
                NavigationLink {
                    QuorumMeetingDetailView(meetingID: meeting.id)
                } label: {
                    row(meeting)
                }
                .listRowBackground(Design.Colors.surface)
            }
            .onDelete { offsets in
                let ids = offsets.map { store.meetings[$0].id }
                Task {
                    for id in ids { await store.delete(id: id) }
                }
            }
        }
        .scrollContentBackground(.hidden)
    }

    private func row(_ meeting: QuorumMeeting) -> some View {
        VStack(alignment: .leading, spacing: Design.Spacing.xxs) {
            Text(meeting.title)
                .font(Design.Typography.headline)
                .foregroundStyle(Design.Colors.foreground)
                .lineLimit(1)
            HStack(spacing: Design.Spacing.xs) {
                Text(meeting.startedAt.formatted(date: .abbreviated, time: .shortened))
                Text("·")
                Text(QuorumClock.format(meeting.duration))
            }
            .font(Design.Typography.caption)
            .foregroundStyle(Design.Colors.secondaryForeground)
            if !meeting.summaryLine.isEmpty {
                Text(meeting.summaryLine)
                    .font(Design.Typography.callout)
                    .foregroundStyle(Design.Colors.secondaryForeground)
                    .lineLimit(2)
            }
        }
        .padding(.vertical, Design.Spacing.xxs)
        .accessibilityElement(children: .combine)
        .accessibilityLabel("\(meeting.title), \(QuorumClock.format(meeting.duration))")
    }

    private var emptyState: some View {
        VStack(spacing: Design.Spacing.sm) {
            Image(systemName: "quote.bubble")
                .font(.system(size: Design.Size.iconHero))
                .foregroundStyle(Design.Colors.tertiaryForeground)
            Text("No meetings yet")
                .font(Design.Typography.sectionTitle)
                .foregroundStyle(Design.Colors.foreground)
            Text("Record one and it is transcribed as it happens, then summarised when you end it.")
                .font(Design.Typography.callout)
                .foregroundStyle(Design.Colors.secondaryForeground)
                .multilineTextAlignment(.center)
                .padding(.horizontal, Design.Spacing.xl)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityElement(children: .combine)
    }

    private var newMeetingButton: some View {
        Button {
            Task { await store.startMeeting() }
        } label: {
            Label("New meeting", systemImage: "mic.fill")
                .labelStyle(.titleAndIcon)
                .brandEyebrow(Design.Colors.background)
                .padding(.horizontal, Design.Spacing.lg)
                .padding(.vertical, Design.Spacing.md)
        }
        .background(Design.Brand.accent)
        .clipShape(Capsule())
        .accessibilityLabel("Start a new meeting recording")
        .disabled(!store.canStartMeeting)
        .opacity(store.canStartMeeting ? 1 : 0.5)
    }
}
