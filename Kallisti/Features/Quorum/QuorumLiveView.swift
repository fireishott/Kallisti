import SwiftUI

/// The meeting in progress: a clock, a level meter, the transcript as it arrives, and the
/// controls.
struct QuorumLiveView: View {
    @Environment(QuorumStore.self) private var store

    var body: some View {
        VStack(spacing: Design.Spacing.md) {
            header
            meter
            heardNames
            transcript
            QuorumMessages()
            controlBar
        }
        .padding(.top, Design.Spacing.md)
        .padding(.bottom, Design.Spacing.xl)
    }

    // MARK: Header

    private var header: some View {
        VStack(spacing: Design.Spacing.xxs) {
            Text(stateLabel)
                .brandEyebrow(stateColor)
            Text(QuorumClock.format(store.elapsed))
                .font(Design.Typography.display)
                .monospacedDigit()
                .foregroundStyle(Design.Colors.foreground)
                .accessibilityLabel("Elapsed \(QuorumClock.format(store.elapsed))")
        }
    }

    private var stateLabel: String {
        switch store.state {
        case .recording: "Recording"
        case .paused: "Paused"
        case .summarising: "Summarising"
        case .idle: ""
        }
    }

    private var stateColor: Color {
        switch store.state {
        case .recording: Design.Colors.danger
        case .paused: Design.Colors.warning
        default: Design.Colors.secondaryForeground
        }
    }

    // MARK: Meter

    /// -60 dBFS and below reads as empty, 0 as full.
    private var meterFraction: Double {
        guard store.state == .recording else { return 0 }
        return max(0, min(1, (Double(store.level) + 60) / 60))
    }

    private var meter: some View {
        GeometryReader { proxy in
            ZStack(alignment: .leading) {
                Capsule().fill(Design.Colors.surface)
                Capsule()
                    .fill(Design.Brand.accent)
                    .frame(width: max(6, proxy.size.width * meterFraction))
                    .animation(Design.Motion.quickResponse, value: meterFraction)
            }
        }
        .frame(height: 8)
        .padding(.horizontal, Design.Spacing.xl)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("Input level")
        .accessibilityValue("\(Int(meterFraction * 100)) percent")
    }

    // MARK: Names heard

    /// Who has been mentioned so far, found on the phone as the transcript arrives.
    @ViewBuilder
    private var heardNames: some View {
        if !store.heardNames.isEmpty {
            HStack(spacing: Design.Spacing.xs) {
                Text("Names heard").brandEyebrow()
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: Design.Spacing.xs) {
                        ForEach(store.heardNames, id: \.self) { name in
                            Text(name)
                                .font(Design.Typography.chip)
                                .foregroundStyle(Design.Colors.foreground)
                                .padding(.horizontal, Design.Spacing.sm)
                                .padding(.vertical, Design.Spacing.xxs)
                                .background(Design.Colors.surface, in: Capsule())
                                .overlay(Capsule().stroke(Design.Colors.border, lineWidth: 1))
                        }
                    }
                }
            }
            .padding(.horizontal, Design.Spacing.lg)
            .accessibilityElement(children: .combine)
            .accessibilityLabel("Names heard: \(store.heardNames.joined(separator: ", "))")
        }
    }

    // MARK: Transcript

    private var transcript: some View {
        ScrollViewReader { proxy in
            ScrollView {
                LazyVStack(alignment: .leading, spacing: Design.Spacing.sm) {
                    if store.segments.isEmpty {
                        Text(store.state == .summarising
                             ? "Making the summary..."
                             : "The transcript appears here a few seconds after each stretch is spoken.")
                            .font(Design.Typography.callout)
                            .foregroundStyle(Design.Colors.tertiaryForeground)
                    }
                    ForEach(store.segments) { segment in
                        HStack(alignment: .top, spacing: Design.Spacing.sm) {
                            Text(QuorumClock.format(segment.startOffset))
                                .font(Design.Typography.caption)
                                .foregroundStyle(Design.Colors.tertiaryForeground)
                            Text(segment.text)
                                .font(Design.Typography.body)
                                .foregroundStyle(Design.Colors.foreground)
                        }
                        .id(segment.id)
                        .accessibilityElement(children: .combine)
                    }
                }
                .padding(.horizontal, Design.Spacing.lg)
            }
            .onChange(of: store.segments.last?.id) { _, newest in
                guard let newest else { return }
                withAnimation(Design.Motion.standard) {
                    proxy.scrollTo(newest, anchor: .bottom)
                }
            }
        }
    }

    // MARK: Controls

    private var controlBar: some View {
        HStack(spacing: Design.Spacing.lg) {
            if store.state == .summarising {
                ProgressView()
                    .tint(Design.Brand.accent)
                    .frame(height: Design.Size.iconHero)
            } else {
                Button {
                    if store.state == .paused { store.resume() } else { store.pause() }
                } label: {
                    Image(systemName: store.state == .paused ? "play.fill" : "pause.fill")
                        .font(.system(size: Design.Size.iconLarge))
                        .foregroundStyle(Design.Colors.foreground)
                        .frame(width: Design.Size.minTapTarget + Design.Spacing.md,
                               height: Design.Size.minTapTarget + Design.Spacing.md)
                        .background(Design.Colors.surface)
                        .overlay(Circle().stroke(Design.Colors.border, lineWidth: 1))
                        .clipShape(Circle())
                }
                .accessibilityLabel(store.state == .paused ? "Resume recording" : "Pause recording")

                Button {
                    Task { await store.endMeeting() }
                } label: {
                    Image(systemName: "stop.fill")
                        .font(.system(size: Design.Size.iconLarge, weight: .semibold))
                        .foregroundStyle(Design.Colors.background)
                        .frame(width: Design.Size.iconHero, height: Design.Size.iconHero)
                        .background(Design.Brand.accent, in: Circle())
                }
                .accessibilityLabel("End meeting")
            }
        }
        .animation(Design.Motion.expressive, value: store.state)
    }
}
