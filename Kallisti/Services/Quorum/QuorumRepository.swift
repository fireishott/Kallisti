import Foundation
import os

/// The only writer for meeting data. Metadata is one JSON index in Application
/// Support, written atomically, with ISO-8601 dates - the same shape the notes
/// repository uses, so the two cannot drift into different habits.
actor QuorumRepository {
    private let fileManager = FileManager.default
    private let directoryName = "Quorum"
    private let indexFileName = "meetings-index.json"
    private let logger = Logger(subsystem: "net.fihonline.kallisti", category: "quorum-repository")
    private let customBaseDirectory: URL?

    private var baseDirectory: URL {
        customBaseDirectory ?? fileManager.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("Kallisti", isDirectory: true)
    }

    private var quorumDirectory: URL {
        baseDirectory.appendingPathComponent(directoryName, isDirectory: true)
    }

    private var indexURL: URL {
        quorumDirectory.appendingPathComponent(indexFileName)
    }

    init(baseDirectory: URL? = nil) {
        self.customBaseDirectory = baseDirectory
    }

    func ensureDirectories() throws {
        try fileManager.createDirectory(at: quorumDirectory, withIntermediateDirectories: true, attributes: nil)
    }

    /// Every saved meeting, newest first.
    func loadMeetings() throws -> [QuorumMeeting] {
        guard fileManager.fileExists(atPath: indexURL.path) else { return [] }
        let data = try Data(contentsOf: indexURL)
        let decoder = JSONDecoder()
        decoder.dateDecodingStrategy = .iso8601
        return try decoder.decode([QuorumMeeting].self, from: data)
            .sorted { $0.startedAt > $1.startedAt }
    }

    /// Replace the whole index. Atomic write.
    func saveMeetings(_ meetings: [QuorumMeeting]) throws {
        try ensureDirectories()
        let encoder = JSONEncoder()
        encoder.dateEncodingStrategy = .iso8601
        encoder.outputFormatting = [.sortedKeys]
        let data = try encoder.encode(meetings)
        try data.write(to: indexURL, options: .atomic)
    }

    /// Insert a meeting, or replace the one with the same id.
    func upsert(_ meeting: QuorumMeeting) throws {
        var meetings = try loadMeetings()
        if let index = meetings.firstIndex(where: { $0.id == meeting.id }) {
            meetings[index] = meeting
        } else {
            meetings.append(meeting)
        }
        try saveMeetings(meetings)
    }

    func delete(id: UUID) throws {
        var meetings = try loadMeetings()
        meetings.removeAll { $0.id == id }
        try saveMeetings(meetings)
    }
}
