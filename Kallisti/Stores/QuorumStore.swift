import Foundation
import Observation
import UIKit
import os

/// The lifecycle of the meeting being recorded.
enum QuorumState: Equatable, Sendable {
    case idle
    case recording
    case paused
    /// The recording has ended and the summary is being made.
    case summarising
}

/// What Settings lets the operator choose about meetings.
struct QuorumPreferences: Sendable, Equatable {
    /// Summarise as soon as the meeting ends.
    var autoSummarise = true
    /// Let the summary replace the default title.
    var autoTitle = true
    /// Carry on after an interruption ends, without waiting for a tap.
    var autoResume = true
    /// Seconds of audio per transcription chunk.
    var chunkSeconds: TimeInterval = 20
    /// Provider-qualified id for the summary turn, or nil to follow the chat model.
    var summaryModel: String?
    /// Work out who is speaking when a meeting ends, and name the speakers where the
    /// transcript allows.
    var identifySpeakers = true
    /// People the operator expects in their meetings. Helps the name detector and the model;
    /// it is never taken as proof anyone was there.
    var knownNames: [String] = []

    static let chunkChoices: [TimeInterval] = [10, 20, 30, 60]

    init() {}

    init(_ settings: UserSettings) {
        autoSummarise = settings.quorumAutoSummarise
        autoTitle = settings.quorumAutoTitle
        autoResume = settings.quorumAutoResume
        chunkSeconds = max(5, min(settings.quorumChunkSeconds, 120))
        identifySpeakers = settings.quorumIdentifySpeakers
        knownNames = settings.quorumKnownNames
            .split(whereSeparator: { ",;\n".contains($0) })
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty }
        if let name = settings.quorumSummaryModelName?.trimmingCharacters(in: .whitespacesAndNewlines), !name.isEmpty {
            if let provider = settings.quorumSummaryProvider?.trimmingCharacters(in: .whitespacesAndNewlines), !provider.isEmpty,
               !name.contains("/") {
                summaryModel = "\(provider)/\(name)"
            } else {
                summaryModel = name
            }
        }
    }
}

/// Owns the meeting in progress and the saved ones.
///
/// Audio comes in as chunks from a recorder, each chunk is transcribed by the daemon in the
/// order it was recorded, and when the meeting ends the transcript is saved first and
/// summarised second - so a summary that fails, or a daemon that is away, never costs the
/// transcript. Nothing here sends anything to anyone: the daemon is the phone's own paired
/// host, and the result is written to the phone.
@MainActor
@Observable
final class QuorumStore {
    private(set) var state: QuorumState = .idle
    private(set) var meetings: [QuorumMeeting] = []
    private(set) var activeMeeting: QuorumMeeting?
    private(set) var elapsed: TimeInterval = 0
    private(set) var level: Float = -160
    /// A refusal the operator can fix (no daemon paired, no speech engine configured,
    /// microphone denied). Same convention as the voice conversation store.
    var blockedReason: String?
    var statusMessage: String?
    var errorMessage: String?
    /// Meeting ids whose summary is being made right now, for a spinner.
    private(set) var summarisingIDs: Set<UUID> = []
    /// Names heard so far in the meeting being recorded, most mentioned first. Found on the
    /// phone as the transcript arrives, so it works before any speaker pass has run.
    private(set) var heardNames: [String] = []
    private var heardCounts: [String: Int] = [:]
    /// Meeting ids whose speakers are being worked out right now.
    private(set) var identifyingIDs: Set<UUID> = []

    private let repository: QuorumRepository
    private let recorder: any QuorumRecording
    private let transcriber: any QuorumTranscribing
    private let summariser: any QuorumSummarising
    /// A reason the meeting cannot start, or nil. The container supplies "no daemon is paired".
    private let readiness: @MainActor () -> String?
    /// Read at the moment each meeting starts and ends, so a change in Settings applies to the
    /// next meeting without rebuilding the store.
    private let preferences: @MainActor () -> QuorumPreferences
    /// Called when a meeting starts or ends, so the rest of the app can react: the voice
    /// conversation cannot start while the microphone is in use for one.
    var onActiveChanged: (@MainActor () -> Void)?
    private let logger = Logger(subsystem: "net.fihonline.kallisti", category: "QuorumStore")

    private var chunkContinuation: AsyncStream<QuorumAudioChunk>.Continuation?
    private var consumerTask: Task<Void, Never>?
    private var tickTask: Task<Void, Never>?
    private var runStartedAt: Date?
    private var elapsedBeforeRun: TimeInterval = 0
    /// Why the recorder is paused, so only an interruption that ends is resumed on its own.
    private var pausedByInterruption = false
    /// Chunks the daemon could not be reached for, tried again as soon as one gets through
    /// and once more when the meeting ends. Kept in memory: a meeting in a lift or a tunnel
    /// loses nothing so long as the app stays alive, which a recording app does.
    private var deferredChunks: [QuorumAudioChunk] = []

    init(
        repository: QuorumRepository = QuorumRepository(),
        recorder: any QuorumRecording,
        transcriber: any QuorumTranscribing,
        summariser: any QuorumSummarising,
        readiness: @escaping @MainActor () -> String? = { nil },
        preferences: @escaping @MainActor () -> QuorumPreferences = { QuorumPreferences() }
    ) {
        self.repository = repository
        self.recorder = recorder
        self.transcriber = transcriber
        self.summariser = summariser
        self.readiness = readiness
        self.preferences = preferences
    }

    // MARK: Derived

    var isMeetingActive: Bool { state != .idle }
    var canStartMeeting: Bool { state == .idle }
    var segments: [QuorumSegment] { activeMeeting?.transcript ?? [] }

    // MARK: Loading

    func load() async {
        do {
            try await repository.ensureDirectories()
            meetings = try await repository.loadMeetings()
        } catch {
            errorMessage = "Meetings could not be read: \(error.localizedDescription)"
        }
    }

    func meeting(id: UUID) -> QuorumMeeting? {
        meetings.first { $0.id == id }
    }

    // MARK: Recording

    func startMeeting() async {
        guard canStartMeeting else { return }
        errorMessage = nil
        statusMessage = nil
        if let reason = readiness() {
            blockedReason = reason
            return
        }
        blockedReason = nil

        guard await recorder.requestPermission() else {
            blockedReason = "Microphone access is off. Turn it on for Kallisti in Settings to record a meeting."
            return
        }

        let (stream, continuation) = AsyncStream<QuorumAudioChunk>.makeStream()
        chunkContinuation = continuation

        do {
            try recorder.start(
                chunkSeconds: preferences().chunkSeconds,
                onChunk: { [weak self] chunk in self?.chunkContinuation?.yield(chunk) },
                onEvent: { [weak self] event in self?.handle(event) }
            )
        } catch {
            chunkContinuation?.finish()
            chunkContinuation = nil
            errorMessage = error.localizedDescription
            return
        }

        let now = Date()
        activeMeeting = QuorumMeeting(title: Self.defaultTitle(for: now), startedAt: now)
        elapsed = 0
        elapsedBeforeRun = 0
        runStartedAt = now
        state = .recording
        pausedByInterruption = false
        deferredChunks = []
        heardNames = []
        heardCounts = [:]
        startTicking()
        onActiveChanged?()
        consumerTask = Task { [weak self] in
            for await chunk in stream {
                guard let self else { return }
                await self.transcribe(chunk)
            }
        }
    }

    func pause() {
        guard state == .recording else { return }
        recorder.pause()
        freezeClock()
        pausedByInterruption = false
        state = .paused
    }

    func resume() {
        guard state == .paused else { return }
        do {
            try recorder.resume()
        } catch {
            errorMessage = "Recording could not resume: \(error.localizedDescription)"
            return
        }
        statusMessage = nil
        pausedByInterruption = false
        runStartedAt = Date()
        state = .recording
    }

    /// Stop recording, save the transcript, then summarise it.
    func endMeeting() async {
        guard state == .recording || state == .paused else { return }
        let background = QuorumBackgroundTask.begin("quorum-end")
        defer { QuorumBackgroundTask.end(background) }

        freezeClock()
        tickTask?.cancel()
        tickTask = nil
        if let last = recorder.stop() {
            chunkContinuation?.yield(last)
        }
        chunkContinuation?.finish()
        chunkContinuation = nil
        // Wait for every chunk, in order, to come back from the daemon, then give anything the
        // daemon could not be reached for one last try.
        await consumerTask?.value
        consumerTask = nil
        await retryDeferred(final: true)
        level = -160

        guard var meeting = activeMeeting else {
            state = .idle
            return
        }
        meeting.duration = elapsed
        activeMeeting = meeting
        await persist(meeting)
        guard !meeting.transcript.isEmpty else {
            statusMessage = "Nothing was transcribed, so there is nothing to summarise."
            finishActive(meeting)
            return
        }

        guard preferences().autoSummarise else {
            statusMessage = "Saved. Open the meeting and tap Summarise to make the summary."
            finishActive(meeting)
            return
        }
        state = .summarising
        if preferences().identifySpeakers {
            await runSpeakers(for: meeting.id)
        }
        let source = latest(meeting.id) ?? meeting
        await runSummary(for: meeting.id, source: source)
        finishActive(activeMeeting ?? meeting)
    }

    private func finishActive(_ meeting: QuorumMeeting) {
        if let index = meetings.firstIndex(where: { $0.id == meeting.id }) {
            meetings[index] = meeting
        }
        activeMeeting = nil
        elapsed = 0
        state = .idle
        pausedByInterruption = false
        deferredChunks = []
        onActiveChanged?()
    }

    // MARK: Chunks

    private func transcribe(_ chunk: QuorumAudioChunk) async {
        // Keep the app running while this chunk is on the wire, even if the operator has just
        // switched apps or locked the phone.
        let background = QuorumBackgroundTask.begin("quorum-chunk")
        defer { QuorumBackgroundTask.end(background) }
        if await send(chunk) {
            await retryDeferred(final: false)
        }
    }

    /// Send one chunk. True when the daemon answered, whether or not there was speech in it;
    /// false when it could not be reached, in which case the chunk is kept for another go.
    private func send(_ chunk: QuorumAudioChunk, maxAttempts: Int = 3) async -> Bool {
        var attempts = 0
        while true {
            attempts += 1
            do {
                let text = try await transcriber.transcribe(wavData: chunk.wavData)
                if !text.isEmpty { append(text: text, at: chunk.startOffset) }
                return true
            } catch let error as DaemonASRService.DaemonASRError {
                if case let .refused(status, _) = error {
                    switch status {
                    case 413:
                        // The chunker should never produce one this large. Record it, drop it,
                        // and keep the meeting going.
                        logger.error("chunk \(chunk.index) refused 413 stt_too_large at \(chunk.wavData.count) bytes")
                        return true
                    case 503:
                        blockedReason = "The daemon has no speech engine configured, so a meeting cannot be transcribed. Set one up on the host, then start again."
                        stopForBlock()
                        return true
                    case 400:
                        return true                  // stt_empty: nothing in the clip, nothing to retry
                    default:
                        break
                    }
                }
                if error.isTransient, attempts < maxAttempts {
                    try? await Task.sleep(for: .seconds(Double(attempts) * 2))
                    continue
                }
                keepForLater(chunk, error)
                return false
            } catch {
                if attempts < maxAttempts {
                    try? await Task.sleep(for: .seconds(Double(attempts) * 2))
                    continue
                }
                keepForLater(chunk, error)
                return false
            }
        }
    }

    /// The daemon could not be reached for this chunk. Keep the audio and say so; it is tried
    /// again when a later chunk gets through and once more when the meeting ends.
    private func keepForLater(_ chunk: QuorumAudioChunk, _ error: Error) {
        logger.error("chunk \(chunk.index) kept for later: \(error.localizedDescription, privacy: .public)")
        if !deferredChunks.contains(where: { $0.index == chunk.index }) {
            deferredChunks.append(chunk)
        }
        statusMessage = "The daemon is not answering. Recording continues, and \(deferredChunks.count) stretch(es) will be transcribed when it is back."
    }

    /// Try the chunks that could not be sent. A `final` pass is the end of the meeting: what
    /// still fails is reported as untranscribed instead of kept.
    private func retryDeferred(final: Bool) async {
        guard !deferredChunks.isEmpty else { return }
        let waiting = deferredChunks
        deferredChunks = []
        var failed: [QuorumAudioChunk] = []
        for chunk in waiting {
            if await send(chunk, maxAttempts: final ? 3 : 1) == false {
                failed.append(chunk)
            }
        }
        deferredChunks = final ? [] : failed
        if final, !failed.isEmpty {
            for chunk in failed { reportChunkFailure(chunk, QuorumError.chunkUnsent) }
        } else if failed.isEmpty, statusMessage?.hasPrefix("The daemon is not answering") == true {
            statusMessage = nil
        }
    }

    private func reportChunkFailure(_ chunk: QuorumAudioChunk, _ error: Error) {
        logger.error("chunk \(chunk.index) could not be transcribed: \(error.localizedDescription, privacy: .public)")
        statusMessage = "A stretch at \(QuorumClock.format(chunk.startOffset)) could not be transcribed."
    }

    private func append(text: String, at offset: TimeInterval) {
        guard var meeting = activeMeeting else { return }
        meeting.transcript.append(QuorumSegment(startOffset: offset, text: text))
        meeting.transcript.sort { $0.startOffset < $1.startOffset }
        activeMeeting = meeting
        noteNames(in: text)
    }

    /// The daemon cannot transcribe at all: stop the recording and keep what there is.
    private func stopForBlock() {
        guard state == .recording || state == .paused else { return }
        _ = recorder.stop()
        chunkContinuation?.finish()
        chunkContinuation = nil
        freezeClock()
        tickTask?.cancel()
        tickTask = nil
        Task { [weak self] in
            guard let self, var meeting = self.activeMeeting else { return }
            meeting.duration = self.elapsed
            await self.persist(meeting)
            self.finishActive(meeting)
        }
    }

    private func handle(_ event: QuorumRecorderEvent) {
        switch event {
        case .interrupted:
            guard state == .recording else { return }
            freezeClock()
            pausedByInterruption = true
            state = .paused
            statusMessage = preferences().autoResume
                ? "Recording paused: something else took the microphone. It resumes by itself when it is free, or tap Resume."
                : "Recording paused: something else took the microphone. Tap Resume when it is free."
        case let .interruptionEnded(shouldResume):
            guard state == .paused, pausedByInterruption else { return }
            if shouldResume, preferences().autoResume {
                resume()
                if state == .recording { statusMessage = nil }
            } else {
                statusMessage = "Recording paused: something else took the microphone. Tap Resume when it is free."
            }
        case .inputLost:
            guard state == .recording else { return }
            freezeClock()
            pausedByInterruption = false
            state = .paused
            statusMessage = "Recording paused: there is no microphone to record from. Tap Resume to try again."
        }
    }

    // MARK: Summary

    /// Make, or re-make, the summary of a saved meeting.
    func summarise(meetingID: UUID) async {
        guard let found = latest(meetingID) else { return }
        await runSummary(for: meetingID, source: found)
    }

    private func runSummary(for id: UUID, source: QuorumMeeting) async {
        guard !source.transcript.isEmpty else { return }
        summarisingIDs.insert(id)
        defer { summarisingIDs.remove(id) }
        let prompt = QuorumSummaryPrompt.build(for: source)
        do {
            let answer = try await summariser.answer(
                prompt: prompt,
                title: "Quorum: \(source.title)",
                model: preferences().summaryModel
            )
            guard let parsed = QuorumSummaryParser.parse(answer) else {
                // Not the agreed shape. Keep the transcript, leave the summary empty, and let
                // the operator ask again. Guessing a shape would invent a record.
                statusMessage = "The summary came back in a shape that could not be read. The transcript is kept; tap Summarise to try again."
                return
            }
            var updated = latest(id) ?? source
            updated.summary = parsed.summary.isEmpty ? nil : parsed.summary
            updated.decisions = parsed.decisions
            updated.actionItems = parsed.actionItems
            updated.followUps = parsed.followUps
            if preferences().autoTitle, let title = parsed.title,
               updated.title == Self.defaultTitle(for: updated.startedAt) {
                updated.title = title
            }
            store(updated)
            await persist(updated)
            statusMessage = nil
        } catch {
            logger.error("summary failed: \(error.localizedDescription, privacy: .public)")
            statusMessage = "The summary could not be made: \(error.localizedDescription). The transcript is kept; tap Summarise to try again."
        }
    }

    private func latest(_ id: UUID) -> QuorumMeeting? {
        if activeMeeting?.id == id { return activeMeeting }
        return meeting(id: id)
    }

    private func store(_ meeting: QuorumMeeting) {
        if activeMeeting?.id == meeting.id { activeMeeting = meeting }
        if let index = meetings.firstIndex(where: { $0.id == meeting.id }) {
            meetings[index] = meeting
        }
    }

    // MARK: Speakers

    private func noteNames(in text: String) {
        let mentions = QuorumNameDetector.mentions(in: text, knownNames: preferences().knownNames)
        guard !mentions.isEmpty else { return }
        for mention in mentions { heardCounts[mention.name, default: 0] += 1 }
        heardNames = heardCounts.sorted { ($0.value, $1.key) > ($1.value, $0.key) }.map(\.key)
    }

    /// Work out, or re-work out, who spoke each stretch and who the speakers are.
    func identifySpeakers(meetingID: UUID) async {
        guard latest(meetingID) != nil else { return }
        await runSpeakers(for: meetingID)
    }

    private func runSpeakers(for id: UUID) async {
        guard let source = latest(id), source.transcript.count >= 2 else { return }
        identifyingIDs.insert(id)
        defer { identifyingIDs.remove(id) }
        let known = preferences().knownNames
        // What the on-phone detector found, stretch by stretch, so the model is told where
        // names came up instead of having to find them again.
        let hints: [(segment: Int, mention: QuorumNameMention)] = source.transcript.enumerated().flatMap { index, segment in
            QuorumNameDetector.mentions(in: segment.text, knownNames: known).map { (segment: index, mention: $0) }
        }
        let prompt = QuorumSpeakerPrompt.build(for: source, hints: hints, knownNames: known)
        do {
            let answer = try await summariser.answer(
                prompt: prompt,
                title: "Quorum speakers: \(source.title)",
                model: preferences().summaryModel
            )
            guard let result = QuorumSpeakerParser.parse(answer, segmentCount: source.transcript.count) else {
                statusMessage = "Who was speaking could not be worked out from the model's answer. The transcript is unchanged; tap Identify speakers to try again."
                return
            }
            var updated = latest(id) ?? source
            updated.apply(result)
            store(updated)
            await persist(updated)
        } catch {
            logger.error("speaker pass failed: \(error.localizedDescription, privacy: .public)")
            statusMessage = "Who was speaking could not be worked out: \(error.localizedDescription). The transcript is unchanged."
        }
    }

    /// The operator says who a speaker is. It beats anything the model decided, and later
    /// passes leave it alone.
    func renameSpeaker(meetingID: UUID, label: String, to name: String) async {
        guard var found = latest(meetingID) else { return }
        found.identify(speaker: label, as: name)
        store(found)
        await persist(found)
    }

    // MARK: Editing

    func rename(id: UUID, to title: String) async {
        guard var found = latest(id) else { return }
        let trimmed = title.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, trimmed != found.title else { return }
        found.title = trimmed
        store(found)
        await persist(found)
    }

    func delete(id: UUID) async {
        do {
            try await repository.delete(id: id)
            meetings.removeAll { $0.id == id }
        } catch {
            errorMessage = "The meeting could not be deleted: \(error.localizedDescription)"
        }
    }

    // MARK: Persistence

    private func persist(_ meeting: QuorumMeeting) async {
        do {
            try await repository.upsert(meeting)
            if let index = meetings.firstIndex(where: { $0.id == meeting.id }) {
                meetings[index] = meeting
            } else {
                meetings.insert(meeting, at: 0)
            }
            meetings.sort { $0.startedAt > $1.startedAt }
        } catch {
            errorMessage = "The meeting could not be saved: \(error.localizedDescription)"
        }
    }

    // MARK: Clock

    private func startTicking() {
        tickTask?.cancel()
        tickTask = Task { [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: .milliseconds(500))
                guard let self else { return }
                self.tick()
            }
        }
    }

    private func tick() {
        level = recorder.level
        if let runStartedAt, state == .recording {
            elapsed = elapsedBeforeRun + Date().timeIntervalSince(runStartedAt)
        }
    }

    private func freezeClock() {
        if let runStartedAt {
            elapsedBeforeRun += Date().timeIntervalSince(runStartedAt)
            elapsed = elapsedBeforeRun
        }
        runStartedAt = nil
    }

    static func defaultTitle(for date: Date) -> String {
        "Meeting " + date.formatted(date: .abbreviated, time: .shortened)
    }
}

// MARK: - Background time

/// Keeps the app alive long enough to finish sending the last chunk and saving, when the
/// operator ends a meeting and locks the phone.
@MainActor
enum QuorumBackgroundTask {
    static func begin(_ name: String) -> UIBackgroundTaskIdentifier {
        UIApplication.shared.beginBackgroundTask(withName: name, expirationHandler: nil)
    }

    static func end(_ identifier: UIBackgroundTaskIdentifier) {
        guard identifier != .invalid else { return }
        UIApplication.shared.endBackgroundTask(identifier)
    }
}

private extension DaemonASRService.DaemonASRError {
    /// A failure worth trying again: the network, or a 5xx from the speech engine.
    var isTransient: Bool {
        switch self {
        case .unreachable: true
        case let .refused(status, _): status >= 500
        default: false
        }
    }
}
