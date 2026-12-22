import SwiftUI

/// One saved meeting: its summary, action items, decisions, follow-ups and the full
/// transcript, with the title editable and a button to make the summary again.
struct QuorumMeetingDetailView: View {
    @Environment(QuorumStore.self) private var store
    let meetingID: UUID
    @State private var titleDraft = ""

    private var meeting: QuorumMeeting? { store.meeting(id: meetingID) }

    var body: some View {
        ZStack {
            Design.Colors.background.ignoresSafeArea()
            if let meeting {
                ScrollView {
                    VStack(alignment: .leading, spacing: Design.Spacing.lg) {
                        titleField(meeting)
                        summarySection(meeting)
                        if !meeting.actionItems.isEmpty { actionItems(meeting) }
                        if !meeting.decisions.isEmpty { bulletSection("Decisions", meeting.decisions) }
                        if !meeting.followUps.isEmpty { bulletSection("Follow-ups", meeting.followUps) }
                        transcriptSection(meeting)
                    }
                    .padding(Design.Spacing.lg)
                }
            } else {
                Text("This meeting is no longer saved.")
                    .font(Design.Typography.callout)
                    .foregroundStyle(Design.Colors.secondaryForeground)
            }
        }
        .navigationBarTitleDisplayMode(.inline)
        .onAppear { titleDraft = meeting?.title ?? "" }
    }

    // MARK: Pieces

    private func titleField(_ meeting: QuorumMeeting) -> some View {
        VStack(alignment: .leading, spacing: Design.Spacing.xxs) {
            TextField("Title", text: $titleDraft)
                .font(Design.Typography.screenTitle2)
                .foregroundStyle(Design.Colors.foreground)
                .submitLabel(.done)
                .onSubmit { Task { await store.rename(id: meeting.id, to: titleDraft) } }
                .accessibilityLabel("Meeting title")
            HStack(spacing: Design.Spacing.xs) {
                Text(meeting.startedAt.formatted(date: .complete, time: .shortened))
                Text("·")
                Text(QuorumClock.format(meeting.duration))
            }
            .font(Design.Typography.caption)
            .foregroundStyle(Design.Colors.secondaryForeground)
        }
    }

    private func summarySection(_ meeting: QuorumMeeting) -> some View {
        VStack(alignment: .leading, spacing: Design.Spacing.xs) {
            HStack {
                Text("Summary").brandEyebrow()
                Spacer()
                Button {
                    Task { await store.summarise(meetingID: meeting.id) }
                } label: {
                    if store.summarisingIDs.contains(meeting.id) {
                        ProgressView().tint(Design.Brand.accent)
                    } else {
                        Label("Summarise", systemImage: "sparkles")
                            .font(Design.Typography.callout)
                    }
                }
                .disabled(store.summarisingIDs.contains(meeting.id) || meeting.transcript.isEmpty)
                .tint(Design.Brand.accent)
                .accessibilityLabel("Summarise this meeting")
            }
            if let summary = meeting.summary, !summary.isEmpty {
                Text(summary)
                    .font(Design.Typography.body)
                    .foregroundStyle(Design.Colors.foreground)
            } else {
                Text("No summary yet.")
                    .font(Design.Typography.callout)
                    .foregroundStyle(Design.Colors.tertiaryForeground)
            }
            if let status = store.statusMessage {
                Text(status)
                    .font(Design.Typography.caption)
                    .foregroundStyle(Design.Colors.secondaryForeground)
            }
        }
    }

    private func actionItems(_ meeting: QuorumMeeting) -> some View {
        VStack(alignment: .leading, spacing: Design.Spacing.xs) {
            Text("Action items").brandEyebrow()
            ForEach(meeting.actionItems) { item in
                HStack(alignment: .top, spacing: Design.Spacing.sm) {
                    Image(systemName: "circle")
                        .font(.system(size: Design.Size.iconSmall))
                        .foregroundStyle(Design.Brand.accent)
                    VStack(alignment: .leading, spacing: Design.Spacing.xxxs) {
                        Text(item.text)
                            .font(Design.Typography.body)
                            .foregroundStyle(Design.Colors.foreground)
                        if item.owner != nil || item.due != nil {
                            HStack(spacing: Design.Spacing.xs) {
                                if let owner = item.owner { Text(owner) }
                                if let due = item.due { Text("due \(due)") }
                            }
                            .font(Design.Typography.caption)
                            .foregroundStyle(Design.Colors.secondaryForeground)
                        }
                    }
                }
                .accessibilityElement(children: .combine)
            }
        }
    }

    private func bulletSection(_ title: String, _ lines: [String]) -> some View {
        VStack(alignment: .leading, spacing: Design.Spacing.xs) {
            Text(title).brandEyebrow()
            ForEach(Array(lines.enumerated()), id: \.offset) { _, line in
                HStack(alignment: .top, spacing: Design.Spacing.sm) {
                    Text("·").foregroundStyle(Design.Brand.accent)
                    Text(line)
                        .font(Design.Typography.body)
                        .foregroundStyle(Design.Colors.foreground)
                }
                .accessibilityElement(children: .combine)
            }
        }
    }

    private func transcriptSection(_ meeting: QuorumMeeting) -> some View {
        VStack(alignment: .leading, spacing: Design.Spacing.xs) {
            Text("Transcript").brandEyebrow()
            if meeting.transcript.isEmpty {
                Text("Nothing was transcribed.")
                    .font(Design.Typography.callout)
                    .foregroundStyle(Design.Colors.tertiaryForeground)
            }
            ForEach(meeting.transcript) { segment in
                HStack(alignment: .top, spacing: Design.Spacing.sm) {
                    Text(QuorumClock.format(segment.startOffset))
                        .font(Design.Typography.caption)
                        .foregroundStyle(Design.Colors.tertiaryForeground)
                    Text(segment.text)
                        .font(Design.Typography.body)
                        .foregroundStyle(Design.Colors.foreground)
                        .textSelection(.enabled)
                }
                .accessibilityElement(children: .combine)
            }
        }
    }
}
