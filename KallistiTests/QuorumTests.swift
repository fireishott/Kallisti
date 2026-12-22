import Foundation
import SwiftUI
import Testing
import UIKit
@testable import Kallisti

// MARK: - Fakes

@MainActor
private final class FakeRecorder: QuorumRecording {
    var level: Float = -30
    var permission = true
    var startCount = 0
    var pauseCount = 0
    var resumeCount = 0
    var stopCount = 0
    var tail: QuorumAudioChunk?
    private(set) var chunkSecondsRequested: TimeInterval?
    private var onChunk: (@MainActor (QuorumAudioChunk) -> Void)?
    private(set) var onEvent: (@MainActor (QuorumRecorderEvent) -> Void)?

    func requestPermission() async -> Bool { permission }

    func start(
        chunkSeconds: TimeInterval,
        onChunk: @escaping @MainActor (QuorumAudioChunk) -> Void,
        onEvent: @escaping @MainActor (QuorumRecorderEvent) -> Void
    ) throws {
        startCount += 1
        chunkSecondsRequested = chunkSeconds
        self.onChunk = onChunk
        self.onEvent = onEvent
    }

    func emit(_ chunk: QuorumAudioChunk) { onChunk?(chunk) }
    func pause() { pauseCount += 1 }
    func resume() throws { resumeCount += 1 }
    func stop() -> QuorumAudioChunk? { stopCount += 1; return tail }
    func cancel() {}
}

@MainActor
private final class FakeTranscriber: QuorumTranscribing {
    var calls = 0
    var failure: Error?
    /// Fail this many calls, then answer.
    var failFirst = 0
    func transcribe(wavData: Data) async throws -> String {
        calls += 1
        if failFirst > 0 {
            failFirst -= 1
            throw DaemonASRService.DaemonASRError.unreachable
        }
        if let failure { throw failure }
        return "said \(calls)"
    }
}

@MainActor
private final class FakeSummariser: QuorumSummarising {
    var reply: String
    var failure: Error?
    var prompts: [String] = []
    var models: [String?] = []
    init(reply: String) { self.reply = reply }
    func answer(prompt: String, title: String, model: String?) async throws -> String {
        prompts.append(prompt)
        models.append(model)
        if let failure { throw failure }
        return reply
    }
}

private func makeChunk(_ index: Int, at start: TimeInterval) -> QuorumAudioChunk {
    QuorumAudioChunk(index: index, startOffset: start, duration: 20, wavData: Data(repeating: 1, count: 64))
}

private func tempDirectory() throws -> URL {
    let url = FileManager.default.temporaryDirectory.appendingPathComponent("quorum-tests-\(UUID().uuidString)")
    try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
    return url
}

private let goodSummary = """
{"title":"Launch review","summary":"The group reviewed the launch plan.","decisions":["Ship on Friday"],\
"actionItems":[{"text":"Send the notes","owner":"Sam","due":"Thursday"}],"followUps":["Confirm the venue"]}
"""

// MARK: - Tests

@Suite
struct QuorumTests {

    // 1. The model on disk

    @Test("A meeting survives a JSON round trip with ISO-8601 dates")
    func meetingRoundTrip() throws {
        let when = Date(timeIntervalSince1970: 1_800_000_000)
        let meeting = QuorumMeeting(
            title: "Planning",
            startedAt: when,
            duration: 125,
            transcript: [
                QuorumSegment(startOffset: 0, text: "hello"),
                QuorumSegment(startOffset: 20, text: "world", speaker: "Sam"),
            ],
            summary: "A short one.",
            actionItems: [QuorumActionItem(text: "Do it", owner: "Sam", due: "Friday")],
            decisions: ["Yes"],
            followUps: ["Later"]
        )
        let encoder = JSONEncoder()
        encoder.dateEncodingStrategy = .iso8601
        let data = try encoder.encode(meeting)
        #expect(String(decoding: data, as: UTF8.self).contains("2027-"), "the date is written as ISO-8601 text")

        let decoder = JSONDecoder()
        decoder.dateDecodingStrategy = .iso8601
        let back = try decoder.decode(QuorumMeeting.self, from: data)
        #expect(back == meeting)
        #expect(back.transcript[1].speaker == "Sam")
        #expect(back.transcript[0].speaker == nil)
    }

    // 2. The repository

    @Test("The repository writes, reads, replaces and deletes against a temporary directory")
    func repositoryRoundTrip() async throws {
        let dir = try tempDirectory()
        defer { try? FileManager.default.removeItem(at: dir) }
        let repository = QuorumRepository(baseDirectory: dir)

        #expect(try await repository.loadMeetings().isEmpty, "nothing on disk reads as no meetings")

        let older = QuorumMeeting(title: "Older", startedAt: Date(timeIntervalSince1970: 1_800_000_000))
        var newer = QuorumMeeting(title: "Newer", startedAt: Date(timeIntervalSince1970: 1_800_100_000))
        try await repository.upsert(older)
        try await repository.upsert(newer)

        var loaded = try await repository.loadMeetings()
        #expect(loaded.map(\.title) == ["Newer", "Older"], "newest first")

        newer.summary = "Now summarised"
        try await repository.upsert(newer)
        loaded = try await repository.loadMeetings()
        #expect(loaded.count == 2, "an upsert of an existing id replaces it")
        #expect(loaded.first?.summary == "Now summarised")

        try await repository.delete(id: older.id)
        loaded = try await repository.loadMeetings()
        #expect(loaded.map(\.title) == ["Newer"])

        let index = dir.appendingPathComponent("Quorum/meetings-index.json")
        #expect(FileManager.default.fileExists(atPath: index.path), "the index is where the guide says")
    }

    // 3. The chunker

    @Test("A recording is cut into several chunks, each under the ceiling, that add up to its length")
    func chunkerCutsAndRebuilds() throws {
        let rate = 44_100.0
        let seconds = 65.0
        var chunker = QuorumAudioChunker(inputSampleRate: rate, chunkSeconds: 20)
        let total = Int(rate * seconds)
        // A tone, fed the way the tap delivers it: in small buffers.
        var produced: [QuorumAudioChunk] = []
        var fed = 0
        while fed < total {
            let n = min(1024, total - fed)
            let samples = (0..<n).map { Float(sin(Double(fed + $0) * 2 * .pi * 440 / rate)) * 0.5 }
            produced += chunker.append(samples)
            fed += n
        }
        if let last = chunker.flush() { produced.append(last) }

        #expect(produced.count > 1, "65 seconds is more than one chunk")
        #expect(produced.count == 4, "three full 20 second chunks and the 5 second tail")
        for chunk in produced {
            #expect(chunk.wavData.count < QuorumAudioChunker.maxChunkBytes, "every chunk is under the byte ceiling")
            let held = try #require(QuorumWAV.duration(of: chunk.wavData))
            #expect(abs(held - chunk.duration) < 0.01, "the file holds the seconds the chunk claims")
        }
        #expect(produced.map(\.index) == Array(0..<produced.count), "in order")
        #expect(zip(produced, produced.dropFirst()).allSatisfy { $0.startOffset < $1.startOffset }, "starts rise")
        let rebuilt = produced.reduce(0) { $0 + $1.duration }
        #expect(abs(rebuilt - seconds) < 0.01, "the chunks in order rebuild the original duration")
        let second = produced[1]
        #expect(abs(second.startOffset - 20) < 0.001, "the second chunk starts where the first ended")
    }

    @Test("The chunk length is clamped so a chunk can never reach the byte ceiling")
    func chunkLengthIsClamped() {
        let chunker = QuorumAudioChunker(inputSampleRate: 48_000, chunkSeconds: 100_000)
        let bytes = chunker.chunkSeconds * QuorumAudioChunker.outputSampleRate * 2
        #expect(bytes < Double(QuorumAudioChunker.maxChunkBytes))
    }

    @Test("A sliver of audio is dropped instead of sent as an empty clip")
    func tinyTailIsDropped() {
        var chunker = QuorumAudioChunker(inputSampleRate: 16_000, chunkSeconds: 20)
        _ = chunker.append([Float](repeating: 0.1, count: 800))   // 0.05 s
        #expect(chunker.flush() == nil)
    }

    // 4. The summary reader

    @Test("A clean JSON summary is read")
    func parsesCleanJSON() throws {
        let parsed = try #require(QuorumSummaryParser.parse(goodSummary))
        #expect(parsed.title == "Launch review")
        #expect(parsed.summary == "The group reviewed the launch plan.")
        #expect(parsed.decisions == ["Ship on Friday"])
        #expect(parsed.followUps == ["Confirm the venue"])
        #expect(parsed.actionItems.count == 1)
        #expect(parsed.actionItems[0].owner == "Sam")
        #expect(parsed.actionItems[0].due == "Thursday")
    }

    @Test("A summary wrapped in a markdown fence is read")
    func parsesFencedJSON() throws {
        let fenced = "```json\n\(goodSummary)\n```"
        let parsed = try #require(QuorumSummaryParser.parse(fenced))
        #expect(parsed.decisions == ["Ship on Friday"])

        let plain = "```\n\(goodSummary)\n```"
        #expect(QuorumSummaryParser.parse(plain) != nil)

        let withSentence = "Here you go:\n\(goodSummary)\nHope that helps."
        #expect(QuorumSummaryParser.parse(withSentence) != nil)
    }

    @Test("Garbage is not a summary, and does not throw")
    func garbageParsesToNothing() {
        #expect(QuorumSummaryParser.parse("I could not summarise that.") == nil)
        #expect(QuorumSummaryParser.parse("") == nil)
        #expect(QuorumSummaryParser.parse("{not json at all}") == nil)
        #expect(QuorumSummaryParser.parse("{}") == nil, "an object with none of the agreed fields is not a summary")
        #expect(QuorumSummaryParser.parse(#"{"unrelated": 1}"#) == nil)
    }

    @Test("Blank owner and due fields read as absent")
    func blankFieldsAreAbsent() throws {
        let raw = #"{"summary":"s","actionItems":[{"text":"Do it","owner":"","due":""}]}"#
        let parsed = try #require(QuorumSummaryParser.parse(raw))
        #expect(parsed.actionItems[0].owner == nil)
        #expect(parsed.actionItems[0].due == nil)
    }

    @Test("The summary prompt carries mm:ss lines and the exact shape")
    func promptShape() {
        let meeting = QuorumMeeting(
            title: "T",
            transcript: [QuorumSegment(startOffset: 65, text: "second line"), QuorumSegment(startOffset: 3725, text: "later")]
        )
        let prompt = QuorumSummaryPrompt.build(for: meeting)
        #expect(prompt.contains("[01:05] second line"))
        #expect(prompt.contains("[1:02:05] later"))
        #expect(prompt.contains(QuorumSummaryPrompt.shape))
    }

    // 5. The store

    @MainActor
    private func makeStore(
        recorder: FakeRecorder,
        transcriber: FakeTranscriber,
        summariser: FakeSummariser,
        directory: URL,
        readiness: @escaping @MainActor () -> String? = { nil },
        preferences: @escaping @MainActor () -> QuorumPreferences = { QuorumPreferences() }
    ) -> QuorumStore {
        QuorumStore(
            repository: QuorumRepository(baseDirectory: directory),
            recorder: recorder,
            transcriber: transcriber,
            summariser: summariser,
            readiness: readiness,
            preferences: preferences
        )
    }

    @Test("A meeting goes idle, recording, paused, recording, idle, and is saved with its summary")
    @MainActor
    func storeStateTransitions() async throws {
        let dir = try tempDirectory()
        defer { try? FileManager.default.removeItem(at: dir) }
        let recorder = FakeRecorder()
        let transcriber = FakeTranscriber()
        let summariser = FakeSummariser(reply: goodSummary)
        let store = makeStore(recorder: recorder, transcriber: transcriber, summariser: summariser, directory: dir)

        #expect(store.state == .idle)
        #expect(store.canStartMeeting)

        await store.startMeeting()
        #expect(store.state == .recording)
        #expect(store.canStartMeeting == false, "one meeting at a time")
        #expect(recorder.startCount == 1)

        recorder.emit(makeChunk(0, at: 0))
        store.pause()
        #expect(store.state == .paused)
        #expect(recorder.pauseCount == 1)

        store.resume()
        #expect(store.state == .recording)
        #expect(recorder.resumeCount == 1)

        recorder.emit(makeChunk(1, at: 20))
        recorder.tail = makeChunk(2, at: 40)
        await store.endMeeting()

        #expect(store.state == .idle)
        #expect(store.activeMeeting == nil)
        #expect(recorder.stopCount == 1)
        #expect(transcriber.calls == 3, "two chunks and the tail, each sent once")

        let saved = try await QuorumRepository(baseDirectory: dir).loadMeetings()
        #expect(saved.count == 1, "the meeting is persisted on end")
        let meeting = try #require(saved.first)
        #expect(meeting.transcript.map(\.text) == ["said 1", "said 2", "said 3"], "in the order they were recorded")
        #expect(meeting.transcript.map(\.startOffset) == [0, 20, 40])
        #expect(meeting.summary == "The group reviewed the launch plan.")
        #expect(meeting.actionItems.first?.owner == "Sam")
        #expect(meeting.title == "Launch review", "a default title is replaced by the summary's")
        #expect(summariser.prompts.count == 1)
        #expect(summariser.prompts[0].contains("[00:00] said 1"))
    }

    @Test("A summary that cannot be read keeps the transcript and leaves the summary empty")
    @MainActor
    func garbageSummaryKeepsTranscript() async throws {
        let dir = try tempDirectory()
        defer { try? FileManager.default.removeItem(at: dir) }
        let recorder = FakeRecorder()
        let store = makeStore(
            recorder: recorder,
            transcriber: FakeTranscriber(),
            summariser: FakeSummariser(reply: "sorry, no"),
            directory: dir
        )
        await store.startMeeting()
        recorder.emit(makeChunk(0, at: 0))
        await store.endMeeting()

        #expect(store.state == .idle)
        let meeting = try #require(store.meetings.first)
        #expect(meeting.summary == nil)
        #expect(meeting.transcript.count == 1, "the transcript is intact")
        #expect(store.statusMessage?.contains("Summarise") == true, "and the operator is told they can ask again")

        let saved = try await QuorumRepository(baseDirectory: dir).loadMeetings()
        #expect(saved.first?.transcript.count == 1, "and it was saved")
    }

    @Test("A summary turn that fails keeps the transcript")
    @MainActor
    func failedSummaryKeepsTranscript() async throws {
        let dir = try tempDirectory()
        defer { try? FileManager.default.removeItem(at: dir) }
        let recorder = FakeRecorder()
        let summariser = FakeSummariser(reply: "")
        summariser.failure = QuorumError.notPaired
        let store = makeStore(recorder: recorder, transcriber: FakeTranscriber(), summariser: summariser, directory: dir)
        await store.startMeeting()
        recorder.emit(makeChunk(0, at: 0))
        await store.endMeeting()

        let meeting = try #require(store.meetings.first)
        #expect(meeting.summary == nil)
        #expect(meeting.transcript.count == 1)

        // Asking again, once the daemon answers, fills it in.
        summariser.failure = nil
        summariser.reply = goodSummary
        await store.summarise(meetingID: meeting.id)
        #expect(store.meeting(id: meeting.id)?.summary == "The group reviewed the launch plan.")
    }

    @Test("A meeting cannot start without a daemon, or without the microphone")
    @MainActor
    func startIsBlockedWithAReason() async throws {
        let dir = try tempDirectory()
        defer { try? FileManager.default.removeItem(at: dir) }

        let unpaired = makeStore(
            recorder: FakeRecorder(), transcriber: FakeTranscriber(), summariser: FakeSummariser(reply: ""),
            directory: dir, readiness: { "No daemon is paired." }
        )
        await unpaired.startMeeting()
        #expect(unpaired.state == .idle)
        #expect(unpaired.blockedReason == "No daemon is paired.")

        let deniedRecorder = FakeRecorder()
        deniedRecorder.permission = false
        let denied = makeStore(
            recorder: deniedRecorder, transcriber: FakeTranscriber(), summariser: FakeSummariser(reply: ""), directory: dir
        )
        await denied.startMeeting()
        #expect(denied.state == .idle)
        #expect(denied.blockedReason?.contains("Microphone") == true)
        #expect(deniedRecorder.startCount == 0, "the audio engine was never touched")
    }

    @Test("A call taking the microphone pauses the meeting and says so")
    @MainActor
    func interruptionPauses() async throws {
        let dir = try tempDirectory()
        defer { try? FileManager.default.removeItem(at: dir) }
        let recorder = FakeRecorder()
        let store = makeStore(
            recorder: recorder, transcriber: FakeTranscriber(), summariser: FakeSummariser(reply: goodSummary), directory: dir
        )
        await store.startMeeting()
        recorder.onEvent?(.interrupted)
        #expect(store.state == .paused)
        #expect(store.statusMessage?.contains("Resume") == true)
        store.resume()
        #expect(store.state == .recording)
        recorder.emit(makeChunk(0, at: 0))
        await store.endMeeting()
        #expect(store.state == .idle)
    }

    @Test("A daemon with no speech engine blocks the meeting and keeps what was recorded")
    @MainActor
    func noSpeechEngineBlocks() async throws {
        let dir = try tempDirectory()
        defer { try? FileManager.default.removeItem(at: dir) }
        let recorder = FakeRecorder()
        let transcriber = FakeTranscriber()
        transcriber.failure = DaemonASRService.DaemonASRError.refused(status: 503, body: "stt_not_configured")
        let store = makeStore(
            recorder: recorder, transcriber: transcriber, summariser: FakeSummariser(reply: goodSummary), directory: dir
        )
        await store.startMeeting()
        recorder.emit(makeChunk(0, at: 0))
        // Give the consumer a turn to meet the refusal.
        for _ in 0..<50 where store.blockedReason == nil { try await Task.sleep(for: .milliseconds(20)) }

        #expect(store.blockedReason?.contains("speech engine") == true)
        for _ in 0..<50 where store.state != .idle { try await Task.sleep(for: .milliseconds(20)) }
        #expect(store.state == .idle, "the meeting stopped")
        #expect(recorder.stopCount == 1)
    }

    // 5b. Working in the background and beside other apps

    @Test("A call that ends hands the microphone back and the meeting carries on by itself")
    @MainActor
    func interruptionEndedResumesAutomatically() async throws {
        let dir = try tempDirectory()
        defer { try? FileManager.default.removeItem(at: dir) }
        let recorder = FakeRecorder()
        let store = makeStore(
            recorder: recorder, transcriber: FakeTranscriber(), summariser: FakeSummariser(reply: goodSummary), directory: dir
        )
        await store.startMeeting()
        recorder.onEvent?(.interrupted)
        #expect(store.state == .paused)
        recorder.onEvent?(.interruptionEnded(shouldResume: true))
        #expect(store.state == .recording, "the system said carrying on is expected, so it did")
        #expect(recorder.resumeCount == 1)

        // The system saying not to resume is respected.
        recorder.onEvent?(.interrupted)
        recorder.onEvent?(.interruptionEnded(shouldResume: false))
        #expect(store.state == .paused)
        #expect(store.statusMessage?.contains("Resume") == true)
    }

    @Test("A deliberate pause is not undone by an interruption ending")
    @MainActor
    func deliberatePauseStaysPaused() async throws {
        let dir = try tempDirectory()
        defer { try? FileManager.default.removeItem(at: dir) }
        let recorder = FakeRecorder()
        let store = makeStore(
            recorder: recorder, transcriber: FakeTranscriber(), summariser: FakeSummariser(reply: goodSummary), directory: dir
        )
        await store.startMeeting()
        store.pause()
        recorder.onEvent?(.interruptionEnded(shouldResume: true))
        #expect(store.state == .paused, "the operator paused it; only the operator resumes it")
    }

    @Test("Auto-resume off leaves the meeting paused after an interruption")
    @MainActor
    func autoResumeCanBeSwitchedOff() async throws {
        let dir = try tempDirectory()
        defer { try? FileManager.default.removeItem(at: dir) }
        let recorder = FakeRecorder()
        var preferences = QuorumPreferences()
        preferences.autoResume = false
        let store = makeStore(
            recorder: recorder, transcriber: FakeTranscriber(), summariser: FakeSummariser(reply: goodSummary),
            directory: dir, preferences: { preferences }
        )
        await store.startMeeting()
        recorder.onEvent?(.interrupted)
        recorder.onEvent?(.interruptionEnded(shouldResume: true))
        #expect(store.state == .paused)
        #expect(recorder.resumeCount == 0)
    }

    @Test("Audio the daemon could not be reached for is kept and transcribed when it answers")
    @MainActor
    func unreachableDaemonDoesNotLoseAudio() async throws {
        let dir = try tempDirectory()
        defer { try? FileManager.default.removeItem(at: dir) }
        let recorder = FakeRecorder()
        let transcriber = FakeTranscriber()
        transcriber.failFirst = 3                       // the first chunk's three attempts
        let store = makeStore(
            recorder: recorder, transcriber: transcriber, summariser: FakeSummariser(reply: goodSummary), directory: dir
        )
        await store.startMeeting()
        recorder.emit(makeChunk(0, at: 0))              // fails every attempt: kept
        recorder.emit(makeChunk(1, at: 20))             // gets through; the first is retried behind it
        await store.endMeeting()

        let meeting = try #require(store.meetings.first)
        #expect(meeting.transcript.count == 2, "both stretches are in the transcript")
        #expect(meeting.transcript.map(\.startOffset) == [0, 20], "in meeting order, though the first arrived last")
    }

    @Test("Summarise-on-end can be switched off, and the model preference reaches the turn")
    @MainActor
    func summaryPreferences() async throws {
        let dir = try tempDirectory()
        defer { try? FileManager.default.removeItem(at: dir) }

        let off = FakeSummariser(reply: goodSummary)
        var preferences = QuorumPreferences()
        preferences.autoSummarise = false
        let recorderOff = FakeRecorder()
        let storeOff = makeStore(
            recorder: recorderOff, transcriber: FakeTranscriber(), summariser: off, directory: dir, preferences: { preferences }
        )
        await storeOff.startMeeting()
        recorderOff.emit(makeChunk(0, at: 0))
        await storeOff.endMeeting()
        #expect(off.prompts.isEmpty, "no summary turn was sent")
        let kept = try #require(storeOff.meetings.first)
        #expect(kept.summary == nil)
        #expect(kept.transcript.count == 1)
        #expect(storeOff.statusMessage?.contains("Summarise") == true)

        let on = FakeSummariser(reply: goodSummary)
        var modelled = QuorumPreferences()
        modelled.summaryModel = "mm/MiniMax-M4"
        modelled.autoTitle = false
        let recorderOn = FakeRecorder()
        let storeOn = makeStore(
            recorder: recorderOn, transcriber: FakeTranscriber(), summariser: on, directory: dir, preferences: { modelled }
        )
        await storeOn.startMeeting()
        #expect(recorderOn.chunkSecondsRequested == 20)
        recorderOn.emit(makeChunk(0, at: 0))
        await storeOn.endMeeting()
        #expect(on.models == ["mm/MiniMax-M4"])
        let titled = try #require(storeOn.meetings.first { $0.id != kept.id })
        #expect(titled.title.hasPrefix("Meeting "), "auto-title off keeps the default title")
    }

    @Test("Settings turn into meeting preferences, with the provider in front of the model")
    func preferencesFromSettings() {
        var settings = UserSettings()
        #expect(QuorumPreferences(settings) == QuorumPreferences(), "the defaults are the defaults")

        settings.quorumAutoSummarise = false
        settings.quorumChunkSeconds = 30
        settings.quorumSummaryModelName = "MiniMax-M4"
        settings.quorumSummaryProvider = "mm"
        let preferences = QuorumPreferences(settings)
        #expect(preferences.autoSummarise == false)
        #expect(preferences.chunkSeconds == 30)
        #expect(preferences.summaryModel == "mm/MiniMax-M4")

        settings.quorumSummaryProvider = nil
        #expect(QuorumPreferences(settings).summaryModel == "MiniMax-M4")
        settings.quorumChunkSeconds = 9_999
        #expect(QuorumPreferences(settings).chunkSeconds == 120, "clamped")
    }

    @Test("Settings written before Quorum existed still decode, with Quorum on its defaults")
    func settingsRoundTripAndLegacy() throws {
        var settings = UserSettings()
        settings.quorumAutoResume = false
        settings.quorumChunkSeconds = 60
        settings.quorumSummaryModelName = "m"
        settings.quorumSummaryProvider = "p"
        let data = try JSONEncoder().encode(settings)
        let back = try JSONDecoder().decode(UserSettings.self, from: data)
        #expect(back.quorumAutoResume == false)
        #expect(back.quorumChunkSeconds == 60)
        #expect(back.quorumSummaryModelName == "m")
        #expect(back.quorumSummaryProvider == "p")

        // A stored blob with no Quorum keys at all.
        var json = try #require(JSONSerialization.jsonObject(with: data) as? [String: Any])
        for key in json.keys where key.hasPrefix("quorum") { json.removeValue(forKey: key) }
        let legacy = try JSONDecoder().decode(UserSettings.self, from: JSONSerialization.data(withJSONObject: json))
        #expect(legacy.quorumAutoSummarise == true)
        #expect(legacy.quorumAutoTitle == true)
        #expect(legacy.quorumAutoResume == true)
        #expect(legacy.quorumChunkSeconds == 20)
        #expect(legacy.quorumSummaryModelName == nil)
    }

    @Test("A chunker taking over mid-meeting continues the timeline")
    func chunkerContinuesTheTimeline() {
        var first = QuorumAudioChunker(inputSampleRate: 16_000, chunkSeconds: 10)
        _ = first.append([Float](repeating: 0.1, count: 16_000 * 25))     // two chunks and 5 s pending
        #expect(abs(first.totalSeconds - 25) < 0.001)
        let handover = first.totalSeconds
        let tail = first.flush()
        #expect(tail != nil)

        // A rebuilt engine builds a new chunker at the same point.
        var second = QuorumAudioChunker(inputSampleRate: 48_000, chunkSeconds: 10, startOffset: handover)
        let chunks = second.append([Float](repeating: 0.1, count: 48_000 * 10))
        #expect(chunks.count == 1)
        #expect(abs(chunks[0].startOffset - 25) < 0.001, "the new chunk starts where the old audio ended")
        #expect(abs(QuorumWAV.duration(of: chunks[0].wavData)! - 10) < 0.01, "and is resampled to the same rate")
    }

    // 6. The shell

    @Test("The third tab and the iPad section are called Quorum, with the quote-bubble icon")
    func shellNamesQuorum() {
        #expect(AppTab.quorum.title == "Quorum")
        #expect(AppTab.quorum.icon == "quote.bubble")
        #expect(AppTab.allCases.map(\.title) == ["Chat", "Inbox", "Quorum", "Notes", "Settings"], "same position as before")
        #expect(SidebarSection.quorum.title == "Quorum")
        #expect(SidebarSection.quorum.icon == "quote.bubble")
        #expect(
            SidebarSection(rawValue: AppTab.quorum.rawValue) == .quorum,
            "the router maps a tab to its sidebar section by raw value, so the two must agree"
        )
        #expect(AppTab.allCases.allSatisfy { SidebarSection(rawValue: $0.rawValue) != nil })
    }

    // 7. The screens draw

    /// Lay a SwiftUI view out in a real window and read it back as an image.
    @MainActor
    private func render<V: View>(_ view: V, size: CGSize = CGSize(width: 390, height: 844)) -> UIImage {
        let host = UIHostingController(rootView: view)
        let window = UIWindow(frame: CGRect(origin: .zero, size: size))
        window.rootViewController = host
        window.makeKeyAndVisible()
        host.view.frame = window.bounds
        host.view.layoutIfNeeded()
        RunLoop.main.run(until: Date().addingTimeInterval(0.6))
        let image = UIGraphicsImageRenderer(size: size).image { _ in
            host.view.drawHierarchy(in: CGRect(origin: .zero, size: size), afterScreenUpdates: true)
        }
        window.isHidden = true
        return image
    }

    /// More than one distinct colour somewhere in the image: it drew something.
    private func isNotBlank(_ image: UIImage) -> Bool {
        guard let cg = image.cgImage, let data = cg.dataProvider?.data, let bytes = CFDataGetBytePtr(data) else { return false }
        let count = CFDataGetLength(data)
        guard count > 8 else { return false }
        var seen = Set<UInt32>()
        var offset = 0
        while offset + 3 < count, seen.count < 8 {
            seen.insert(UInt32(bytes[offset]) << 16 | UInt32(bytes[offset + 1]) << 8 | UInt32(bytes[offset + 2]))
            offset += 4 * 97
        }
        return seen.count > 3
    }

    /// Write a PNG when the run asks for pictures, with `TEST_RUNNER_QUORUM_SNAPSHOT_DIR`.
    private func save(_ image: UIImage, named name: String) {
        guard let directory = ProcessInfo.processInfo.environment["QUORUM_SNAPSHOT_DIR"], !directory.isEmpty else { return }
        try? FileManager.default.createDirectory(atPath: directory, withIntermediateDirectories: true)
        try? image.pngData()?.write(to: URL(fileURLWithPath: directory).appendingPathComponent("\(name).png"))
    }

    @Test("The Quorum screen, the live view and a meeting detail all draw")
    @MainActor
    func screensDraw() async throws {
        let dir = try tempDirectory()
        defer { try? FileManager.default.removeItem(at: dir) }
        let repository = QuorumRepository(baseDirectory: dir)
        try await repository.upsert(QuorumMeeting(
            title: "Launch review",
            startedAt: Date().addingTimeInterval(-3600),
            duration: 1_834,
            transcript: [
                QuorumSegment(startOffset: 0, text: "Let's start with the launch checklist."),
                QuorumSegment(startOffset: 24, text: "Venue is confirmed, catering is not."),
            ],
            summary: "The group reviewed the launch checklist. The venue is confirmed and catering is open.",
            actionItems: [QuorumActionItem(text: "Confirm catering", owner: "Sam", due: "Thursday")],
            decisions: ["Ship on Friday"],
            followUps: ["Confirm the venue contract"]
        ))

        let recorder = FakeRecorder()
        let store = QuorumStore(
            repository: repository,
            recorder: recorder,
            transcriber: FakeTranscriber(),
            summariser: FakeSummariser(reply: goodSummary)
        )
        await store.load()
        let saved = try #require(store.meetings.first)

        // The list.
        let list = render(NavigationStack { QuorumScreen() }.environment(store))
        save(list, named: "quorum-list")
        #expect(isNotBlank(list))

        // The detail.
        let detail = render(NavigationStack { QuorumMeetingDetailView(meetingID: saved.id) }.environment(store))
        save(detail, named: "quorum-detail")
        #expect(isNotBlank(detail))

        // The live view, with a line of transcript in it.
        await store.startMeeting()
        recorder.emit(makeChunk(0, at: 0))
        for _ in 0..<50 where store.segments.isEmpty { try await Task.sleep(for: .milliseconds(20)) }
        let live = render(NavigationStack { QuorumScreen() }.environment(store))
        save(live, named: "quorum-live")
        #expect(isNotBlank(live))
        #expect(store.segments.count == 1)
        await store.endMeeting()
    }
}
