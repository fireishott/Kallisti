import Foundation

/// What a summary turn is asked, and how its answer is read.
///
/// The model is asked for strict JSON and nothing else. Models wrap it in a markdown fence
/// anyway, so the reader tolerates that one habit. It does not tolerate anything else: an
/// answer that is not the agreed shape is `nil`, the transcript is kept untouched, and the
/// operator can ask again. A guessed shape would put invented decisions in a record of what
/// people actually said.
enum QuorumSummaryPrompt {
    /// The exact shape the model is asked to return.
    static let shape =
        #"{"title":"...","summary":"...","decisions":["..."],"actionItems":[{"text":"...","owner":"...","due":"..."}],"followUps":["..."]}"#

    static func build(for meeting: QuorumMeeting) -> String {
        build(transcript: meeting.transcriptText)
    }

    static func build(transcript: String) -> String {
        """
        Below is the timestamped transcript of a meeting. Summarise it.

        Answer with strict JSON and nothing else: no prose before or after it, no markdown fence. \
        Use exactly this shape, and leave a list empty rather than inventing an entry:

        \(shape)

        "summary" is a short paragraph of what was discussed. "decisions" are things the group \
        agreed. "actionItems" are tasks somebody took on; "owner" and "due" are the person and \
        date that were actually said, or an empty string when none were. "followUps" are open \
        questions or things to revisit. Only use what the transcript says.

        Transcript:
        \(transcript)
        """
    }
}

/// A parsed summary.
struct QuorumSummary: Equatable, Sendable {
    var title: String?
    var summary: String
    var decisions: [String]
    var actionItems: [QuorumActionItem]
    var followUps: [String]
}

enum QuorumSummaryParser {
    /// Read a model's answer, or return nil if it is not the agreed shape.
    static func parse(_ raw: String) -> QuorumSummary? {
        guard let json = extractJSON(from: raw),
              let data = json.data(using: .utf8),
              let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else { return nil }

        let summary = (object["summary"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        let decisions = strings(object["decisions"])
        let followUps = strings(object["followUps"])
        let items = actionItems(object["actionItems"])

        // An object with none of the agreed fields is not a summary, whatever else it holds.
        guard !summary.isEmpty || !decisions.isEmpty || !items.isEmpty || !followUps.isEmpty else {
            return nil
        }
        let title = (object["title"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
        return QuorumSummary(
            title: (title?.isEmpty == false) ? title : nil,
            summary: summary,
            decisions: decisions,
            actionItems: items,
            followUps: followUps
        )
    }

    /// The JSON object in `raw`: the whole string, or what is inside a markdown fence, or
    /// the outermost braces when a model added a sentence around it.
    static func extractJSON(from raw: String) -> String? {
        var text = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if text.hasPrefix("```") {
            var lines = text.split(separator: "\n", omittingEmptySubsequences: false).map(String.init)
            lines.removeFirst()                                  // ``` or ```json
            if let last = lines.lastIndex(where: { $0.trimmingCharacters(in: .whitespaces).hasPrefix("```") }) {
                lines.removeSubrange(last...)
            }
            text = lines.joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines)
        }
        guard let open = text.firstIndex(of: "{"), let close = text.lastIndex(of: "}"), open < close else {
            return nil
        }
        return String(text[open...close])
    }

    private static func strings(_ value: Any?) -> [String] {
        (value as? [Any] ?? [])
            .compactMap { $0 as? String }
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty }
    }

    private static func actionItems(_ value: Any?) -> [QuorumActionItem] {
        (value as? [Any] ?? []).compactMap { entry in
            if let text = entry as? String {
                let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
                return trimmed.isEmpty ? nil : QuorumActionItem(text: trimmed)
            }
            guard let dictionary = entry as? [String: Any],
                  let text = (dictionary["text"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines),
                  !text.isEmpty
            else { return nil }
            func field(_ key: String) -> String? {
                guard let value = (dictionary[key] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines),
                      !value.isEmpty else { return nil }
                return value
            }
            return QuorumActionItem(text: text, owner: field("owner"), due: field("due"))
        }
    }
}
