import Foundation
import NaturalLanguage

// MARK: - Names heard

/// How a name came up in what was said.
enum QuorumMentionKind: String, Sendable, Equatable {
    /// Spoken to: "Thanks, Sam", "Sam, can you take that?", "over to you, Priya".
    case addressed
    /// A speaker naming themselves: "I'm Dana", "this is Dana from finance".
    case introduced
    /// Talked about: "Sam said the venue is confirmed".
    case referred
}

struct QuorumNameMention: Sendable, Equatable {
    let name: String
    let kind: QuorumMentionKind
}

/// Finds the names in a stretch of transcript, and says how each one was used.
///
/// This runs on the phone and needs no network, so the live view can show who has been
/// mentioned while the meeting is still going. The system's own language model finds the
/// personal names (`NLTagger`); a short list of people the operator expects to be in the
/// room is added to it, so a name the model does not know is still caught. How a name was
/// used is read from the words around it. It is a lead, not a verdict: whether the person
/// addressed is the next one to speak, and who they are, is worked out over the whole
/// transcript by `QuorumSpeakerPrompt`.
enum QuorumNameDetector {
    /// Words the language model sometimes takes for a name that no one would address.
    private static let notNames: Set<String> = [
        "monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday",
        "january", "february", "march", "april", "may", "june", "july", "august",
        "september", "october", "november", "december", "okay", "yes", "yeah", "thanks",
        "thank", "hello", "hey", "hi", "good", "morning", "afternoon", "evening", "sure",
        "right", "well", "so", "and", "the", "this", "that", "next", "team", "everyone",
        "everybody", "folks", "guys", "all",
    ]

    /// Capitalised words that open a sentence or follow a greeting without being a person.
    private static let notNamesMore: Set<String> = [
        "sorry", "please", "actually", "however", "also", "then", "now", "listen", "look",
        "anyway", "alright", "great", "fine", "here", "back", "just", "maybe", "perhaps",
        "hello", "welcome", "everything", "everyone", "someone", "anyone", "nobody", "can",
        "could", "would", "will", "what", "how", "when", "where", "why", "who", "which",
        "ready", "done", "happy", "glad", "not", "still", "going", "from", "with", "for",
        "chair", "chairman", "moderator", "host", "speaker", "sir", "madam", "doctor",
    ]

    /// A capitalised word following a hand-over or an introduction, found without the language
    /// model, because the model misses names at the start of a sentence ("Thanks, Priya.").
    private static let afterLead = try! NSRegularExpression(
        pattern: #"\b(?i:thanks|thank you|hey|hi|hello|okay|ok|over to(?: you)?|back to(?: you)?|go ahead|let'?s hear from|good (?:morning|afternoon|evening)|welcome|i'?m|i am|this is|my name is|it'?s)[,.]?\s+([A-Z][a-zA-Z'\-]{1,19})\b"#
    )
    /// "Marcus, can you...": a sentence opening on a name and a question put to them.
    private static let vocative = try! NSRegularExpression(
        pattern: #"(?:^|[.?!]\s+)([A-Z][a-zA-Z'\-]{1,19}),\s+(?:can|could|would|will|do|did|are|have|what|how|when|why|any|you)\b"#
    )

    /// Before the name: how a person is called on or introduces themselves.
    private static let addressLead = try! NSRegularExpression(
        pattern: #"\b(?:thanks|thank you|thank|hey|hi|hello|okay|ok|so|right|yes|and|but|over to(?: you)?|back to(?: you)?|go ahead|ask|let'?s hear from|good (?:morning|afternoon|evening)|welcome|please|sorry)[,.\s]*$"#,
        options: [.caseInsensitive]
    )
    private static let introLead = try! NSRegularExpression(
        pattern: #"\b(?:i'?m|i am|this is|my name is|name'?s|it'?s|call me|speaking)\s*$"#,
        options: [.caseInsensitive]
    )

    static func mentions(in text: String, knownNames: [String] = []) -> [QuorumNameMention] {
        var found: [(range: Range<String.Index>, name: String)] = []

        let tagger = NLTagger(tagSchemes: [.nameType])
        tagger.string = text
        tagger.enumerateTags(
            in: text.startIndex..<text.endIndex,
            unit: .word,
            scheme: .nameType,
            options: [.omitWhitespace, .omitPunctuation, .omitOther, .joinNames]
        ) { tag, range in
            if tag == .personalName {
                found.append((range, String(text[range])))
            }
            return true
        }

        // Names the language model missed, caught from how they are used.
        let whole = NSRange(text.startIndex..., in: text)
        for expression in [afterLead, vocative] {
            for match in expression.matches(in: text, range: whole) {
                guard let range = Range(match.range(at: 1), in: text) else { continue }
                let word = String(text[range])
                guard !notNames.contains(word.lowercased()), !notNamesMore.contains(word.lowercased()),
                      word.first?.isUppercase == true,
                      !found.contains(where: { $0.range.overlaps(range) })
                else { continue }
                found.append((range, word))
            }
        }

        // A name the operator said to expect is a name, whatever the model thinks of it.
        for known in knownNames {
            let wanted = known.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !wanted.isEmpty else { continue }
            var cursor = text.startIndex
            while let hit = text.range(of: wanted, options: [.caseInsensitive, .diacriticInsensitive], range: cursor..<text.endIndex) {
                if isWholeWord(hit, in: text), !found.contains(where: { $0.range.overlaps(hit) }) {
                    found.append((hit, String(text[hit])))
                }
                cursor = hit.upperBound
            }
        }

        var results: [QuorumNameMention] = []
        for item in found.sorted(by: { $0.range.lowerBound < $1.range.lowerBound }) {
            let name = item.name.trimmingCharacters(in: .whitespacesAndNewlines)
            guard name.count >= 2, !notNames.contains(name.lowercased()) else { continue }
            let mention = QuorumNameMention(name: canonical(name), kind: kind(of: item.range, in: text))
            results.append(mention)
        }
        return results
    }

    /// Title-case, so "sam" and "SAM" are one person.
    static func canonical(_ name: String) -> String {
        name.split(separator: " ").map { part in
            part.prefix(1).uppercased() + part.dropFirst().lowercased()
        }.joined(separator: " ")
    }

    private static func isWholeWord(_ range: Range<String.Index>, in text: String) -> Bool {
        if range.lowerBound > text.startIndex {
            let before = text[text.index(before: range.lowerBound)]
            if before.isLetter || before.isNumber { return false }
        }
        if range.upperBound < text.endIndex {
            let after = text[range.upperBound]
            if after.isLetter || after.isNumber { return false }
        }
        return true
    }

    private static func kind(of range: Range<String.Index>, in text: String) -> QuorumMentionKind {
        let before = String(text[..<range.lowerBound].suffix(40))
        let after = String(text[range.upperBound...].prefix(6))
        let beforeRange = NSRange(before.startIndex..., in: before)

        if introLead.firstMatch(in: before, range: beforeRange) != nil { return .introduced }
        if addressLead.firstMatch(in: before, range: beforeRange) != nil { return .addressed }

        let trimmedAfter = after.trimmingCharacters(in: .whitespaces)
        let startsSentence = before.trimmingCharacters(in: .whitespaces).isEmpty
            || before.trimmingCharacters(in: .whitespaces).last.map { ".?!".contains($0) } == true
        // "Sam, can you take that?" - a name opening a sentence and followed by a comma.
        if startsSentence, trimmedAfter.hasPrefix(",") { return .addressed }
        // "What do you think, Alex?" - a name closing a question put to someone.
        if trimmedAfter.hasPrefix("?"), before.lowercased().contains("you") { return .addressed }
        return .referred
    }
}

// MARK: - Who is who

/// What the model is asked to work out, and how its answer is read.
enum QuorumSpeakerPrompt {
    static let shape =
        #"{"participants":[{"label":"Speaker 1","name":"Sam or null","confidence":0.0,"evidence":"short reason"}],"segments":[{"id":0,"speaker":"Speaker 1"}]}"#

    static func build(for meeting: QuorumMeeting, hints: [(segment: Int, mention: QuorumNameMention)], knownNames: [String]) -> String {
        let lines = meeting.transcript.enumerated().map { index, segment in
            "[\(index)] [\(QuorumClock.format(segment.startOffset))] \(segment.text)"
        }.joined(separator: "\n")

        let heard = hints.isEmpty
            ? "(none found by the name detector)"
            : hints.map { "segment \($0.segment): \($0.mention.name) was \($0.mention.kind.rawValue)" }.joined(separator: "\n")
        let expected = knownNames.isEmpty
            ? ""
            : "\nPeople the operator said to expect (they may or may not be present; do not assume): \(knownNames.joined(separator: ", ")).\n"

        return """
        Below is the transcript of a meeting, one numbered stretch per line. It was transcribed from \
        audio with no speaker marks, so each stretch is a few seconds to half a minute of speech and \
        may contain more than one person.

        Work out who is speaking in each stretch, and who the speakers are by name where the \
        transcript allows it. Rules:
        - Give every distinct voice a label "Speaker 1", "Speaker 2" and so on, in the order they \
        first speak. Use the same label for the same person throughout.
        - Change speaker where the content changes hands: a question and its answer, a person \
        introducing themselves, someone being handed the floor, a reply to being addressed.
        - A person who is addressed by name ("Thanks, Sam", "Sam, can you take that?", "over to \
        you, Priya") is usually the NEXT one to speak, not the one speaking. The person who says \
        the name is NOT that person.
        - A person who says "I'm Dana" or "this is Dana" is Dana. That is strong evidence.
        - Someone talked about in the third person ("Sam said...") is not necessarily present.
        - Only give a name when the transcript supports it. Otherwise leave "name" null. \
        "confidence" is 0 to 1; use below 0.5 for a guess and say why in "evidence".
        - If a stretch holds two speakers, give the one who speaks most of it.
        - Use only stretches that exist. Do not invent words, names or people.

        Names the detector heard, with how each was used:
        \(heard)
        \(expected)
        Answer with strict JSON and nothing else: no prose, no markdown fence. Exactly this shape:

        \(shape)

        Transcript:
        \(lines)
        """
    }
}

struct QuorumSpeakerResult: Equatable, Sendable {
    var participants: [QuorumParticipant]
    /// Transcript index to speaker label.
    var assignments: [Int: String]
}

enum QuorumSpeakerParser {
    /// Read a model's answer, or return nil if it is not the agreed shape.
    static func parse(_ raw: String, segmentCount: Int) -> QuorumSpeakerResult? {
        guard let json = QuorumSummaryParser.extractJSON(from: raw),
              let data = json.data(using: .utf8),
              let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else { return nil }

        var participants: [QuorumParticipant] = []
        for entry in object["participants"] as? [[String: Any]] ?? [] {
            guard let label = (entry["label"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines),
                  !label.isEmpty, !participants.contains(where: { $0.label == label })
            else { continue }
            let name = (entry["name"] as? String)
                .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
                .flatMap { $0.isEmpty || $0.lowercased() == "null" ? nil : QuorumNameDetector.canonical($0) }
            let rawConfidence = (entry["confidence"] as? Double) ?? (entry["confidence"] as? NSNumber)?.doubleValue ?? 0
            let evidence = (entry["evidence"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
            participants.append(QuorumParticipant(
                label: label,
                name: name,
                confidence: min(1, max(0, rawConfidence)),
                evidence: (evidence?.isEmpty == false) ? evidence : nil
            ))
        }

        var assignments: [Int: String] = [:]
        for entry in object["segments"] as? [[String: Any]] ?? [] {
            guard let id = (entry["id"] as? Int) ?? (entry["id"] as? NSNumber)?.intValue,
                  (0..<segmentCount).contains(id),
                  let speaker = (entry["speaker"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines),
                  !speaker.isEmpty
            else { continue }
            assignments[id] = speaker
            if !participants.contains(where: { $0.label == speaker }) {
                participants.append(QuorumParticipant(label: speaker))
            }
        }

        // An answer that assigns nobody to anything is not a result.
        guard !assignments.isEmpty else { return nil }
        // Two labels claiming one name is the model contradicting itself: keep the surer one.
        var bestFor: [String: Int] = [:]
        for (index, participant) in participants.enumerated() {
            guard let name = participant.name?.lowercased() else { continue }
            if let other = bestFor[name] {
                if participants[other].confidence >= participant.confidence {
                    participants[index].name = nil
                    participants[index].confidence = 0
                    participants[index].evidence = "The same name was given to \(participants[other].label)."
                } else {
                    participants[other].name = nil
                    participants[other].confidence = 0
                    participants[other].evidence = "The same name was given to \(participant.label)."
                    bestFor[name] = index
                }
            } else {
                bestFor[name] = index
            }
        }
        return QuorumSpeakerResult(participants: participants, assignments: assignments)
    }
}

extension QuorumMeeting {
    /// Put a speaker result on the meeting. Stretches the model did not mention keep whatever
    /// speaker they had; a name the operator set by hand (confidence 1) is never replaced.
    mutating func apply(_ result: QuorumSpeakerResult) {
        for (index, label) in result.assignments where transcript.indices.contains(index) {
            transcript[index].speaker = label
        }
        for incoming in result.participants {
            if let existing = participants.firstIndex(where: { $0.label == incoming.label }) {
                if participants[existing].confidence >= 1, participants[existing].name != nil { continue }
                participants[existing] = incoming
            } else {
                participants.append(incoming)
            }
        }
        participants.sort { Self.labelOrder($0.label) < Self.labelOrder($1.label) }
    }

    /// "Speaker 2" before "Speaker 10"; anything else after, by name.
    private static func labelOrder(_ label: String) -> String {
        if let number = Int(label.filter(\.isNumber)) {
            return String(format: "a%06d", number)
        }
        return "b" + label
    }

    /// Set who a speaker is by hand. This is the operator knowing better than the model.
    mutating func identify(speaker label: String, as name: String) {
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        let value = trimmed.isEmpty ? nil : trimmed
        if let index = participants.firstIndex(where: { $0.label == label }) {
            participants[index].name = value
            participants[index].confidence = value == nil ? 0 : 1
            participants[index].evidence = value == nil ? nil : "Set by you."
        } else {
            participants.append(QuorumParticipant(
                label: label, name: value, confidence: value == nil ? 0 : 1, evidence: value == nil ? nil : "Set by you."
            ))
        }
    }
}
