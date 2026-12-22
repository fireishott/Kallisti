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
    /// Who the speakers are, as far as the transcript lets anyone say. Empty until speakers
    /// have been identified.
    var participants: [QuorumParticipant]

    init(
        id: UUID = UUID(),
        title: String,
        startedAt: Date = Date(),
        duration: TimeInterval = 0,
        transcript: [QuorumSegment] = [],
        summary: String? = nil,
        actionItems: [QuorumActionItem] = [],
        decisions: [String] = [],
        followUps: [String] = [],
        participants: [QuorumParticipant] = []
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
        self.participants = participants
    }

    private enum CodingKeys: String, CodingKey {
        case id, title, startedAt, duration, transcript, summary
        case actionItems, decisions, followUps, participants
    }

    /// Meetings saved before speakers existed have no `participants`; they read as none.
    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        id = try container.decode(UUID.self, forKey: .id)
        title = try container.decode(String.self, forKey: .title)
        startedAt = try container.decode(Date.self, forKey: .startedAt)
        duration = try container.decode(TimeInterval.self, forKey: .duration)
        transcript = try container.decode([QuorumSegment].self, forKey: .transcript)
        summary = try container.decodeIfPresent(String.self, forKey: .summary)
        actionItems = try container.decode([QuorumActionItem].self, forKey: .actionItems)
        decisions = try container.decode([String].self, forKey: .decisions)
        followUps = try container.decode([String].self, forKey: .followUps)
        participants = try container.decodeIfPresent([QuorumParticipant].self, forKey: .participants) ?? []
    }

    /// The name to show for a segment's speaker: the person's name when it is known well
    /// enough, the label otherwise, nothing when the segment has no speaker.
    func speakerName(for segment: QuorumSegment) -> String? {
        guard let label = segment.speaker, !label.isEmpty else { return nil }
        return participants.first { $0.label == label }?.display ?? label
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
            .map { segment in
                let who = speakerName(for: segment).map { "\($0): " } ?? ""
                return "[\(QuorumClock.format(segment.startOffset))] \(who)\(segment.text)"
            }
            .joined(separator: "\n")
    }
}

struct QuorumSegment: Codable, Sendable, Identifiable, Equatable {
    var id: UUID
    var startOffset: TimeInterval
    var text: String
    /// The label of the speaker ("Speaker 1"), which `QuorumMeeting.participants` maps to a
    /// name when one is known. Nil until speakers have been identified.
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

/// One person in a meeting. The label is what the transcript says ("Speaker 2"); the name is
/// who that turned out to be, when anyone could tell.
struct QuorumParticipant: Codable, Sendable, Identifiable, Equatable {
    var id: String { label }
    var label: String
    var name: String?
    /// 0 to 1: how sure the name is. A name the operator typed is 1.
    var confidence: Double
    /// The words or turns that point at the name, so it can be checked.
    var evidence: String?

    init(label: String, name: String? = nil, confidence: Double = 0, evidence: String? = nil) {
        self.label = label
        self.name = name
        self.confidence = confidence
        self.evidence = evidence
    }

    /// Below this a name is a guess, and is shown as one.
    static let confidentEnough = 0.5

    /// What to put in a transcript: the name when it is solid, "Speaker 2 (maybe Dana)" when
    /// it is a guess, the bare label when there is no name at all.
    var display: String {
        guard let name, !name.isEmpty else { return label }
        return confidence >= Self.confidentEnough ? name : "\(label) (maybe \(name))"
    }
}
