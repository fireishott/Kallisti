import Foundation

/// One recorded meeting: the transcript, and what was made of it.
///
/// Everything here is local. A meeting is written to the phone's own storage by
/// `QuorumRepository`, and nothing in this file knows about a network.
struct QuorumMeeting: Codable, Sendable, Identifiable, Equatable {
    var id: UUID
    var title: String
    var startedAt: Date
    var duration: TimeInterval
    var transcript: [QuorumSegment]
    var summary: String?
    var actionItems: [QuorumActionItem]
    var decisions: [String]
    var followUps: [String]

    init(
        id: UUID = UUID(),
        title: String,
        startedAt: Date = Date(),
        duration: TimeInterval = 0,
        transcript: [QuorumSegment] = [],
        summary: String? = nil,
        actionItems: [QuorumActionItem] = [],
        decisions: [String] = [],
        followUps: [String] = []
    ) {
        self.id = id
        self.title = title
        self.startedAt = startedAt
        self.duration = duration
        self.transcript = transcript
        self.summary = summary
        self.actionItems = actionItems
        self.decisions = decisions
        self.followUps = followUps
    }

    /// The first sentence of the summary, for a list row. Empty when there is none.
    var summaryLine: String {
        guard let summary, !summary.isEmpty else { return "" }
        let firstLine = summary.split(whereSeparator: \.isNewline).first.map(String.init) ?? summary
        return firstLine
    }

    /// The transcript as `[mm:ss] text` lines, the shape a summary is asked from.
    var transcriptText: String {
        transcript
            .map { "[\(QuorumClock.format($0.startOffset))] \($0.text)" }
            .joined(separator: "\n")
    }
}

struct QuorumSegment: Codable, Sendable, Identifiable, Equatable {
    var id: UUID
    var startOffset: TimeInterval
    var text: String
    /// Nil until diarization exists.
    var speaker: String?

    init(id: UUID = UUID(), startOffset: TimeInterval, text: String, speaker: String? = nil) {
        self.id = id
        self.startOffset = startOffset
        self.text = text
        self.speaker = speaker
    }
}

struct QuorumActionItem: Codable, Sendable, Identifiable, Equatable {
    var id: UUID
    var text: String
    var owner: String?
    var due: String?

    init(id: UUID = UUID(), text: String, owner: String? = nil, due: String? = nil) {
        self.id = id
        self.text = text
        self.owner = owner
        self.due = due
    }
}

/// `mm:ss`, or `h:mm:ss` once a meeting passes the hour.
enum QuorumClock {
    static func format(_ seconds: TimeInterval) -> String {
        let total = max(0, Int(seconds.rounded(.down)))
        let hours = total / 3600
        let minutes = (total % 3600) / 60
        let secs = total % 60
        if hours > 0 {
            return String(format: "%d:%02d:%02d", hours, minutes, secs)
        }
        return String(format: "%02d:%02d", minutes, secs)
    }
}
