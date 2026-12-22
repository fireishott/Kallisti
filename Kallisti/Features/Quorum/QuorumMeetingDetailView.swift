import SwiftUI

/// One saved meeting: its summary, action items, decisions, follow-ups and the full
/// transcript, with the title editable and a button to make the summary again.
struct QuorumMeetingDetailView: View {
    @Environment(QuorumStore.self) private var store
    let meetingID: UUID
    @State private var titleDraft = ""
    @State private var renaming: QuorumParticipant?
    @State private var renameDraft = ""

    private var meeting: QuorumMeeting? { store.meeting(id: meetingID) }

    var body: some View {
        ZStack {
            Design.Colors.background.ignoresSafeArea()
            if let meeting {
                ScrollView {
                    VStack(alignment: .leading, spacing: Design.Spacing.lg) {
                        titleField(meeting)
                        summarySection(meeting)
                        speakersSection(meeting)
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
        .alert("Who is \(renaming?.label ?? "this")?", isPresented: Binding(
            get: { renaming != nil },
            set: { if !$0 { renaming = nil } }
        )) {
            TextField("Name", text: $renameDraft)
            Button("Save") {
                if let renaming {
                    let draft = renameDraft
                    Task { await store.renameSpeaker(meetingID: meetingID, label: renaming.label, to: draft) }
                }
                renaming = nil
            }
            Button("Cancel", role: .cancel) { renaming = nil }
        } message: {
            Text("This replaces what was worked out, everywhere in the transcript.")
        }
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

    /// Who was in the meeting, as far as the transcript says, with the reason for each name.
    private func speakersSection(_ meeting: QuorumMeeting) -> some View {
        VStack(alignment: .leading, spacing: Design.Spacing.xs) {
            HStack {
                Text("Speakers").brandEyebrow()
                Spacer()
                Button {
                    Task { await store.identifySpeakers(meetingID: meeting.id) }
                } label: {
                    if store.identifyingIDs.contains(meeting.id) {
                        ProgressView().tint(Design.Brand.accent)
                    } else {
                        Label(meeting.participants.isEmpty ? "Identify" : "Redo", systemImage: "person.2.wave.2")
                            .font(Design.Typography.callout)
                    }
                }
                .disabled(store.identifyingIDs.contains(meeting.id) || meeting.transcript.count < 2)
                .tint(Design.Brand.accent)
                .accessibilityLabel("Identify the speakers")
            }
            if meeting.participants.isEmpty {
                Text("Who was speaking has not been worked out yet. Names are found from how people are addressed and introduced, so a meeting where nobody says a name will show Speaker 1, Speaker 2.")
                    .font(Design.Typography.callout)
                    .foregroundStyle(Design.Colors.tertiaryForeground)
            }
            ForEach(meeting.participants) { participant in
                Button {
                    renameDraft = participant.name ?? ""
                    renaming = participant
                } label: {
                    HStack(alignment: .top, spacing: Design.Spacing.sm) {
                        Image(systemName: "person.circle")
                            .font(.system(size: Design.Size.iconMedium))
                            .foregroundStyle(Design.Brand.accent)
                        VStack(alignment: .leading, spacing: Design.Spacing.xxxs) {
                            Text(participant.display)
                                .font(Design.Typography.body)
                                .foregroundStyle(Design.Colors.foreground)
                            if let evidence = participant.evidence {
                                Text(evidence)
                                    .font(Design.Typography.caption)
                                    .foregroundStyle(Design.Colors.secondaryForeground)
                                    .multilineTextAlignment(.leading)
                            }
                        }
                        Spacer(minLength: 0)
                        Image(systemName: "pencil")
                            .font(.system(size: Design.Size.iconSmall))
                            .foregroundStyle(Design.Colors.tertiaryForeground)
                    }
                }
                .buttonStyle(.plain)
                .accessibilityElement(children: .combine)
                .accessibilityLabel("\(participant.display). Double tap to say who this is.")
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
                    VStack(alignment: .leading, spacing: Design.Spacing.xxxs) {
                        if let who = meeting.speakerName(for: segment) {
                            Text(who)
                                .font(Design.Typography.caption)
                                .foregroundStyle(Design.Brand.accent)
                        }
                        Text(segment.text)
                            .font(Design.Typography.body)
                            .foregroundStyle(Design.Colors.foreground)
                            .textSelection(.enabled)
                    }
                }
                .accessibilityElement(children: .combine)
            }
        }
    }
}
