import SwiftUI
import WidgetKit

/// Glanceable Kallisti status.
///
/// The widget leads with whatever is actually blocked, because that is the only
/// reason to look at it: an approval the daemon is waiting on, a question it
/// asked, or messages that arrived while the app was closed. When nothing is
/// waiting it stays quiet and says so in as few words as possible.
struct KallistiStatusWidget: Widget {
    let kind = "KallistiStatus"

    var body: some WidgetConfiguration {
        StaticConfiguration(kind: kind, provider: KallistiTimelineProvider()) { entry in
            KallistiStatusView(entry: entry)
                .containerBackground(for: .widget) {
                    Color(.systemBackground)
                }
        }
        .configurationDisplayName("Kallisti Status")
        .description("What needs you right now: approvals, questions, unread replies, and the next scheduled run.")
        .supportedFamilies([
            .systemSmall,
            .systemMedium,
            .accessoryCircular,
            .accessoryRectangular,
            .accessoryInline,
        ])
    }
}

// MARK: - Views

private struct KallistiStatusView: View {
    let entry: KallistiWidgetEntry
    @Environment(\.widgetFamily) var family

    private var data: KallistiWidgetData { entry.data }

    var body: some View {
        switch family {
        case .systemSmall:          smallView
        case .systemMedium:         mediumView
        case .accessoryCircular:    circularView
        case .accessoryRectangular: rectangularView
        case .accessoryInline:      inlineView
        default:                    smallView
        }
    }

    // MARK: Shared pieces

    /// One short line describing what wants attention. This is the headline on
    /// every family, so it is the most important string in the widget.
    private var attentionHeadline: String {
        switch data.attention {
        case .approval(let n):
            return n == 1 ? "Needs approval" : "\(n) need approval"
        case .clarify(let n):
            return n == 1 ? "Has a question" : "\(n) questions"
        case .unread(let n):
            return n == 1 ? "1 new reply" : "\(n) new replies"
        case .streaming:
            return "Working…"
        case .scheduled(let title, let at):
            return "\(title) \(at.formatted(.relative(presentation: .named)))"
        case .draft:
            return "Draft waiting"
        case .idle(let online):
            return online ? "Ready" : "Offline"
        case .unpaired:
            return "Not connected"
        }
    }

    private var attentionSymbol: String {
        switch data.attention {
        case .approval:  return "checkmark.shield"
        case .clarify:   return "questionmark.bubble"
        case .unread:    return "envelope.badge"
        case .streaming: return "ellipsis.bubble"
        case .scheduled: return "clock"
        case .draft:     return "pencil.line"
        case .idle:      return data.hostOnline ? "circle.fill" : "circle.slash"
        case .unpaired:  return "link.badge.plus"
        }
    }

    /// Accent only when something is blocked; otherwise the widget stays in the
    /// system's neutral colours so it does not compete for attention it has not
    /// earned.
    private var accent: Color {
        data.needsAttention ? KallistiBrand.accent : .secondary
    }

    private func deepLink() -> URL {
        let path: String
        switch data.attention {
        case .approval:            path = "approvals"
        case .clarify, .draft:     path = "chat"
        case .scheduled:           path = "cron"
        case .unpaired:            path = "chat"
        case .unread, .streaming:  path = "chat"
        case .idle:                path = "chat"
        }
        return URL(string: "kallisti://\(path)") ?? URL(fileURLWithPath: "/")
    }

    private var statusDot: some View {
        Circle()
            .fill(data.hostOnline ? KallistiBrand.accent : Color.gray)
            .frame(width: 7, height: 7)
    }

    /// The quiet supporting line: the last thing that happened, or the draft, or
    /// nothing worth saying.
    private var subline: String {
        if let preview = data.lastMessagePreview, !preview.isEmpty { return preview }
        if let draft = data.draftPreview, !draft.isEmpty { return draft }
        return data.hostName ?? "Kallisti"
    }

    // MARK: Small

    private var smallView: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                KallistiBrandIcon(size: 18)
                Text("Kallisti")
                    .font(.system(.caption2, design: .monospaced))
                    .textCase(.uppercase)
                    .tracking(1.0)
                    .foregroundStyle(.secondary)
                Spacer(minLength: 0)
                statusDot
            }

            Spacer(minLength: 0)

            HStack(spacing: 4) {
                Image(systemName: attentionSymbol)
                    .font(.caption2)
                Text(attentionHeadline)
                    .font(.system(.subheadline, design: .rounded).weight(.semibold))
                    .lineLimit(2)
                    .minimumScaleFactor(0.8)
            }
            .foregroundStyle(accent)

            Spacer(minLength: 0)

            Text(subline)
                .font(.caption2)
                .foregroundStyle(.tertiary)
                .lineLimit(2)
        }
        .widgetURL(deepLink())
    }

    // MARK: Medium

    private var mediumView: some View {
        HStack(alignment: .top, spacing: 10) {
            VStack(alignment: .leading, spacing: 5) {
                HStack(spacing: 6) {
                    KallistiBrandIcon(size: 16)
                    Text("Kallisti")
                        .font(.system(.caption2, design: .monospaced))
                        .textCase(.uppercase)
                        .tracking(1.0)
                        .foregroundStyle(.secondary)
                    Spacer(minLength: 0)
                    statusDot
                }

                HStack(spacing: 5) {
                    Image(systemName: attentionSymbol)
                        .font(.caption)
                    Text(attentionHeadline)
                        .font(.system(.headline, design: .rounded))
                        .lineLimit(2)
                        .minimumScaleFactor(0.8)
                }
                .foregroundStyle(accent)

                Spacer(minLength: 0)

                if let preview = data.lastMessagePreview, !preview.isEmpty {
                    Text(preview)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(3)
                }
            }

            // The right rail is the "next up" column: what the widget knows that
            // is ahead of you rather than behind you.
            VStack(alignment: .trailing, spacing: 6) {
                if let at = data.nextScheduledAt,
                   let title = data.nextScheduledTitle,
                   at > .now {
                    VStack(alignment: .trailing, spacing: 1) {
                        Text(at, style: .relative)
                            .font(.caption2.monospacedDigit())
                            .foregroundStyle(.secondary)
                        Text(title)
                            .font(.caption2)
                            .foregroundStyle(.tertiary)
                            .lineLimit(1)
                    }
                }
                if let steps = data.steps {
                    Label("\(steps.formatted())", systemImage: "figure.walk")
                        .font(.caption2)
                        .foregroundStyle(.tertiary)
                }
                if data.voiceSessionActive {
                    Label("Voice", systemImage: "waveform")
                        .font(.caption2)
                        .foregroundStyle(KallistiBrand.accent)
                }
                Spacer(minLength: 0)
            }
        }
        .widgetURL(deepLink())
    }

    // MARK: Circular

    private var circularView: some View {
        ZStack {
            AccessoryWidgetBackground()
            VStack(spacing: 1) {
                Image(systemName: attentionSymbol)
                    .font(.headline)
                    .widgetAccentable()
                if case .approval(let n) = data.attention, n > 1 {
                    Text("\(n)")
                        .font(.system(.caption2, design: .rounded).weight(.bold))
                }
            }
        }
        .widgetURL(deepLink())
    }

    // MARK: Rectangular

    private var rectangularView: some View {
        VStack(alignment: .leading, spacing: 1) {
            HStack(spacing: 4) {
                Image(systemName: attentionSymbol)
                    .font(.caption2)
                    .widgetAccentable()
                Text(attentionHeadline)
                    .font(.system(.caption, design: .rounded).weight(.semibold))
                    .lineLimit(1)
                Spacer(minLength: 0)
                if data.voiceSessionActive {
                    Image(systemName: "waveform").font(.caption2)
                }
            }
            Text(subline)
                .font(.caption2)
                .foregroundStyle(.secondary)
                .lineLimit(2)
        }
        .widgetURL(deepLink())
    }

    // MARK: Inline (above the clock)

    private var inlineView: some View {
        // Inline has room for one short phrase in a single Label.
        Label(attentionHeadline, systemImage: attentionSymbol)
            .widgetURL(deepLink())
    }
}

// MARK: - Previews

#Preview("Small", as: .systemSmall) {
    KallistiStatusWidget()
} timeline: {
    KallistiWidgetEntry.placeholder
    KallistiWidgetEntry(date: .now, data: .empty)
}

#Preview("Circular", as: .accessoryCircular) {
    KallistiStatusWidget()
} timeline: {
    KallistiWidgetEntry.placeholder
}

#Preview("Rectangular", as: .accessoryRectangular) {
    KallistiStatusWidget()
} timeline: {
    KallistiWidgetEntry.placeholder
}
